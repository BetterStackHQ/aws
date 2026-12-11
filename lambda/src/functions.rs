//! Properties of Lambda functions for the metrics Lambda. `ListFunctions` returns 50 functions per
//! call and has no filter, so an account with thousands of functions needs hundreds of calls. An
//! invocation reads the listing for a limited time, and the next one continues where it stopped.
//! The last complete listing stays in use until the next one is complete.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};
use std::time::Duration;

use tokio::time::{Instant, sleep};

use crate::Fields;
use crate::config::Config;
use crate::metrics::{ERROR_TTL, MetricsApi};

/// A listing starts at the earliest this long after the one before it started.
const LISTING_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// A listing starts at the earliest this long after the one before it ended, so a listing that
/// takes most of an hour is not followed by the next one at once.
const LISTING_REST: Duration = Duration::from_secs(30 * 60);

/// The listing and the one-off lookups of one invocation stop when they have taken this long
/// together, and the batch goes on with the properties the cache has. The Lambda itself times out
/// after 120 seconds.
const LOOKUP_BUDGET: Duration = Duration::from_secs(60);

/// How long one invocation reads a listing when an earlier one is complete. The batch does not
/// need the new listing, so it waits for a short time only.
const LATER_LISTING_BUDGET: Duration = Duration::from_secs(3);

/// The wait between two pages of such a listing. `ListFunctions` shares a limit of 15 requests per
/// second with most other calls to the Lambda API in the account.
const PAGE_PAUSE: Duration = Duration::from_millis(200);

/// A later listing is late when it is not complete this long after the time it could start. A
/// container with few batches, or one that was idle, can take hours to read it in short steps,
/// and the properties in use get old.
const LISTING_GRACE: Duration = Duration::from_secs(10 * 60);

/// How long one invocation reads a late listing, with no wait between pages. The other half of
/// the 60 seconds stays for lookups.
const LATE_LISTING_BUDGET: Duration = Duration::from_secs(30);

/// A page that fails this many times in a row sends the listing back to the first page, as the
/// marker of the page may be what AWS refuses.
const FAILURES_BEFORE_RESTART: u32 = 30;

/// Properties of Lambda functions by name.
#[derive(Default)]
pub struct FunctionCache {
    /// The last complete listing, and the one-off lookups made after it while no listing was read.
    items: HashMap<String, Fields>,
    /// The listing that is being read.
    listing: Option<Listing>,
    /// No listing starts before this time. `None` until the first listing is complete.
    next_listing: Option<Instant>,
    /// Functions whose one-off lookup failed since the last complete listing.
    failed: HashSet<String>,
    /// How long the listing and the one-off lookups of this invocation have taken.
    spent: Duration,
}

struct Listing {
    started: Instant,
    /// The functions on the pages read so far, and the one-off lookups since the start.
    items: HashMap<String, Fields>,
    /// The marker of the next page, `None` for the first page.
    marker: Option<String>,
    /// How many times in a row the next page has failed.
    failures: u32,
    /// After a page fails, no page is read before this time.
    retry_at: Option<Instant>,
}

impl FunctionCache {
    /// The properties of a function: from the last complete listing, else from the listing that
    /// is being read. Both hold the one-off lookups made in their time.
    pub fn get(&self, name: &str) -> Option<&Fields> {
        self.items
            .get(name)
            .or_else(|| self.listing.as_ref()?.items.get(name))
    }

    /// Reads pages of a listing that is due, until the listing is complete, a page fails or the
    /// time for it in this invocation is over. An invocation calls it once, before its lookups.
    pub async fn list(&mut self, api: &impl MetricsApi, config: &Config) {
        let now = Instant::now();
        self.read_pages(api, config, now).await;
        self.spent = now.elapsed();
    }

    async fn read_pages(&mut self, api: &impl MetricsApi, config: &Config, now: Instant) {
        if self.listing.is_none() {
            if self.next_listing.is_some_and(|at| now < at) {
                return;
            }
            config.log("Listing Lambda functions");
            self.listing = Some(Listing {
                started: now,
                items: HashMap::new(),
                marker: None,
                failures: 0,
                retry_at: None,
            });
        }
        let Some(listing) = &mut self.listing else {
            return;
        };
        if listing.retry_at.is_some_and(|at| now < at) {
            return;
        }
        let (budget, pause) = match self.next_listing {
            // Without a complete listing the batch has no properties to use, so it waits longer
            None => (LOOKUP_BUDGET, false),
            Some(due) if now >= due + LISTING_GRACE => (LATE_LISTING_BUDGET, false),
            Some(_) => (LATER_LISTING_BUDGET, true),
        };
        loop {
            let (functions, next) = match api.list_functions(listing.marker.as_deref()).await {
                Ok(page) => page,
                Err(e) => {
                    config.log(format!("Error listing Lambda functions: {e}"));
                    listing.failures += 1;
                    if listing.failures == FAILURES_BEFORE_RESTART {
                        listing.marker = None;
                    }
                    listing.retry_at = Some(Instant::now() + ERROR_TTL);
                    return;
                }
            };
            listing.items.extend(functions);
            listing.failures = 0;
            if next.is_none() {
                break;
            }
            listing.marker = next;
            if now.elapsed() >= budget {
                config.log("The listing of Lambda functions continues in the next invocation");
                return;
            }
            if pause {
                sleep(PAGE_PAUSE).await;
            }
        }
        if let Some(listing) = self.listing.take() {
            config.log(format!("Cached {} Lambda functions", listing.items.len()));
            self.items = listing.items;
            self.failed.clear();
            // A cache TTL of more than the hour and its spread is used as it is
            let interval = config.cache_ttl.max(spread(LISTING_INTERVAL, random()));
            self.next_listing =
                Some((listing.started + interval).max(Instant::now() + LISTING_REST));
        }
    }

    /// Looks up one function that no listing has, as a listing can be older than the function. A
    /// lookup that fails is not tried again before the next complete listing. The time for the
    /// lookups of an invocation starts with its call to `list`.
    pub async fn backfill(&mut self, api: &impl MetricsApi, config: &Config, name: &str) {
        // A first listing that stops for the invocation has used all of the time, so no lookup
        // runs for a function it has not reached. After a page failed, the lookups use the rest.
        if self.get(name).is_some() || self.failed.contains(name) || self.spent >= LOOKUP_BUDGET {
            return;
        }
        config.log(format!("Backfilling {name}"));
        let started = Instant::now();
        match api.get_function(name).await {
            Ok(properties) => {
                // A listing that is being read keeps the function when it is complete, as the
                // lookup is newer than its start. A page read later has the newer properties.
                let items = match &mut self.listing {
                    Some(listing) => &mut listing.items,
                    None => &mut self.items,
                };
                items.insert(name.to_string(), properties);
            }
            Err(e) => {
                config.log(format!("Error backfilling {name}: {e}"));
                self.failed.insert(name.to_string());
            }
        }
        self.spent += started.elapsed();
    }
}

/// `interval` plus up to a fifth of it, for a `random` number from 0 to 999. Containers that start
/// together then do not read their later listings at the same time.
fn spread(interval: Duration, random: u32) -> Duration {
    interval + interval / 5000 * random
}

/// A number from 0 to 999.
fn random() -> u32 {
    (RandomState::new().hash_one(0u8) % 1000) as u32
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;
    use crate::config::test_config;
    use crate::fake::{FakeApi, fields};

    const MILLISECOND: Duration = Duration::from_millis(1);
    const SECOND: Duration = Duration::from_secs(1);
    const MINUTE: Duration = Duration::from_secs(60);

    /// `count` pages with one function each, `function-0` on the first page, all on `runtime`.
    fn pages(count: usize, runtime: &str) -> Vec<Vec<(String, Fields)>> {
        (0..count)
            .map(|page| vec![(format!("function-{page}"), fields(&[("Runtime", runtime)]))])
            .collect()
    }

    fn runtime(name: &str) -> Fields {
        fields(&[("Runtime", name)])
    }

    #[tokio::test(start_paused = true)]
    async fn reads_every_page_of_a_listing_that_fits_in_one_invocation() {
        let api = FakeApi::default();
        api.function_pages(pages(3, "ruby3.4"));
        let mut functions = FunctionCache::default();

        functions.list(&api, &test_config()).await;

        assert_eq!(api.pages_asked(), [0, 1, 2]);
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-2"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_past_a_page_without_functions() {
        let api = FakeApi::default();
        api.function_pages(vec![
            vec![],
            vec![("function-1".to_string(), runtime("ruby3.4"))],
        ]);
        let mut functions = FunctionCache::default();

        functions.list(&api, &test_config()).await;

        assert_eq!(api.pages_asked(), [0, 1]);
        assert_eq!(functions.get("function-1"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_the_next_page_of_the_first_listing_one_second_before_the_60_seconds() {
        let api = FakeApi::default();
        api.function_pages(pages(3, "ruby3.4"));
        api.delay("list_functions", 59 * SECOND);
        let mut functions = FunctionCache::default();
        let started = Instant::now();

        functions.list(&api, &test_config()).await;

        // The pages are asked for at 0 and 59 seconds
        assert_eq!(api.pages_asked(), [0, 1]);
        assert_eq!(started.elapsed(), 118 * SECOND);
    }

    #[tokio::test(start_paused = true)]
    async fn stops_the_first_listing_after_60_seconds_and_continues_in_the_next_invocation() {
        let api = FakeApi::default();
        api.function_pages(pages(5, "ruby3.4"));
        api.delay("list_functions", 20 * SECOND);
        let mut functions = FunctionCache::default();
        let started = Instant::now();

        functions.list(&api, &test_config()).await;

        assert_eq!(started.elapsed(), 60 * SECOND);
        assert_eq!(api.pages_asked(), [0, 1, 2]);
        assert_eq!(functions.get("function-2"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-3"), None);

        functions.list(&api, &test_config()).await;

        assert_eq!(api.pages_asked(), [0, 1, 2, 3, 4]);
        assert_eq!(functions.get("function-4"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn starts_the_later_listings_of_200_containers_in_every_quarter_of_the_12_minutes() {
        let api = FakeApi::default();
        let mut containers: Vec<FunctionCache> =
            (0..200).map(|_| FunctionCache::default()).collect();
        for functions in &mut containers {
            functions.list(&api, &test_config()).await;
        }

        // No container lists again before 60 minutes
        advance(60 * MINUTE - MILLISECOND).await;
        for functions in &mut containers {
            functions.list(&api, &test_config()).await;
        }
        assert_eq!(api.calls("list_functions"), 200);

        // Some containers list again by 63, 66, 69 and 72 minutes, and all of them by 72 minutes.
        // No container in one of the quarters has a chance of 0.75 to the power of 200.
        let mut listed = 200;
        for quarter in 1..=4 {
            advance(3 * MINUTE).await;
            for functions in &mut containers {
                functions.list(&api, &test_config()).await;
            }
            assert!(api.calls("list_functions") > listed, "quarter {quarter}");
            listed = api.calls("list_functions");
        }
        assert_eq!(listed, 400);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_the_cache_ttl_when_it_is_longer_than_an_hour() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.4"));
        let mut config = test_config();
        config.cache_ttl = 120 * MINUTE;
        let mut functions = FunctionCache::default();
        functions.list(&api, &config).await;

        advance(119 * MINUTE + 59 * SECOND).await;
        functions.list(&api, &config).await;
        assert_eq!(api.calls("list_functions"), 1);

        advance(SECOND).await;
        functions.list(&api, &config).await;
        assert_eq!(api.calls("list_functions"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_30_minutes_after_a_listing_that_took_50_minutes() {
        let api = FakeApi::default();
        api.function_pages(pages(50, "ruby3.4"));
        api.delay("list_functions", MINUTE);
        let mut functions = FunctionCache::default();
        let started = Instant::now();
        // A page takes the whole time of an invocation, so each invocation reads one page
        for _ in 0..50 {
            functions.list(&api, &test_config()).await;
        }
        assert_eq!(started.elapsed(), 50 * MINUTE);
        assert_eq!(api.calls("list_functions"), 50);

        advance(29 * MINUTE + 59 * SECOND).await;
        functions.list(&api, &test_config()).await;
        assert_eq!(api.calls("list_functions"), 50);

        advance(SECOND).await;
        functions.list(&api, &test_config()).await;
        assert_eq!(api.calls("list_functions"), 51);
    }

    /// A config whose next listing can start exactly 80 minutes after the last one started.
    fn config_with_a_ttl_of_80_minutes() -> Config {
        let mut config = test_config();
        config.cache_ttl = 80 * MINUTE;
        config
    }

    #[tokio::test(start_paused = true)]
    async fn reads_a_later_listing_for_3_seconds_per_invocation_with_a_pause_after_each_page() {
        let api = FakeApi::default();
        api.function_pages(pages(2, "ruby3.3"));
        let config = config_with_a_ttl_of_80_minutes();
        let mut functions = FunctionCache::default();
        functions.list(&api, &config).await;
        // One millisecond more and the listing is late
        advance(90 * MINUTE - MILLISECOND).await;
        api.function_pages(pages(20, "ruby3.4"));
        let started = Instant::now();

        functions.list(&api, &config).await;

        // A page every 200 ms: the page asked for at 3 seconds is the 16th and the last
        assert_eq!(started.elapsed(), 3 * SECOND);
        assert_eq!(api.calls("list_functions"), 2 + 16);
        // The complete listing stays in use, and a function it lacks comes from the pages read
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.3")));
        assert_eq!(functions.get("function-15"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-16"), None);

        functions.list(&api, &config).await;

        assert_eq!(api.calls("list_functions"), 2 + 20);
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-19"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_a_later_listing_that_is_10_minutes_late_for_30_seconds_with_no_pause() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.3"));
        let config = config_with_a_ttl_of_80_minutes();
        let mut functions = FunctionCache::default();
        functions.list(&api, &config).await;
        advance(90 * MINUTE).await;
        api.function_pages(pages(40, "ruby3.4"));
        api.delay("list_functions", SECOND);
        let started = Instant::now();

        functions.list(&api, &config).await;

        // A page every second: the page that ends at 30 seconds is the 30th and the last
        assert_eq!(started.elapsed(), 30 * SECOND);
        assert_eq!(api.calls("list_functions"), 1 + 30);
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.3")));

        functions.list(&api, &config).await;

        assert_eq!(started.elapsed(), 40 * SECOND);
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_a_later_listing_that_failed_for_10_minutes_as_a_late_one() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.3"));
        let config = config_with_a_ttl_of_80_minutes();
        let mut functions = FunctionCache::default();
        functions.list(&api, &config).await;
        advance(80 * MINUTE).await;
        api.function_pages(pages(40, "ruby3.4"));
        api.fail("list_functions");
        for _ in 0..10 {
            functions.list(&api, &config).await;
            advance(MINUTE).await;
        }
        api.recover("list_functions");
        let started = Instant::now();

        functions.list(&api, &config).await;

        // With no pause the 40 pages take no time
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(api.calls("list_functions"), 1 + 10 + 40);
        assert_eq!(functions.get("function-39"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn reads_the_listing_of_a_container_that_was_idle_for_hours_as_a_late_one() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.3"));
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        advance(180 * MINUTE).await;
        api.function_pages(pages(40, "ruby3.4"));
        let started = Instant::now();

        functions.list(&api, &test_config()).await;

        // With the pauses of a listing in time, the 40 pages take 7.4 seconds and 3 invocations
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-39"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn drops_a_function_that_the_next_complete_listing_does_not_have() {
        let api = FakeApi::default();
        api.function_pages(pages(2, "ruby3.4"));
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        advance(73 * MINUTE).await;
        api.function_pages(pages(1, "ruby3.4"));

        functions.list(&api, &test_config()).await;

        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-1"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn continues_from_the_page_that_failed_after_a_minute() {
        let api = FakeApi::default();
        api.function_pages(pages(3, "ruby3.4"));
        api.delay("list_functions", MINUTE);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");

        functions.list(&api, &test_config()).await;
        advance(59 * SECOND).await;
        functions.list(&api, &test_config()).await;
        assert_eq!(api.pages_asked(), [0, 1]);

        api.recover("list_functions");
        advance(SECOND).await;
        functions.list(&api, &test_config()).await;
        assert_eq!(api.pages_asked(), [0, 1, 1, 2]);
        assert_eq!(functions.get("function-2"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn starts_from_the_first_page_again_after_a_page_failed_30_times_in_a_row() {
        let api = FakeApi::default();
        api.function_pages(pages(3, "ruby3.4"));
        api.delay("list_functions", MINUTE);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");
        for _ in 0..30 {
            functions.list(&api, &test_config()).await;
            advance(MINUTE).await;
        }
        // The functions on the pages read before stay
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
        api.recover("list_functions");

        functions.list(&api, &test_config()).await;

        let mut asked = vec![0];
        asked.extend([1; 30]);
        asked.extend([0, 1, 2]);
        assert_eq!(api.pages_asked(), asked);
    }

    #[tokio::test(start_paused = true)]
    async fn counts_the_time_to_the_next_listing_from_the_first_start_of_a_listing_that_started_again()
     {
        let api = FakeApi::default();
        api.function_pages(pages(2, "ruby3.4"));
        api.delay("list_functions", MINUTE);
        let mut config = test_config();
        config.cache_ttl = 80 * MINUTE;
        let mut functions = FunctionCache::default();
        // The listing starts at 0 minutes and reads the first page until 1 minute
        functions.list(&api, &config).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");
        // The second page fails from 1 to 30 minutes, and the listing goes back to the first page
        for _ in 0..30 {
            functions.list(&api, &config).await;
            advance(MINUTE).await;
        }
        api.recover("list_functions");
        functions.list(&api, &config).await;
        assert_eq!(api.calls("list_functions"), 1 + 30 + 2);

        // 80 minutes after the start at 0 minutes, not after the new start at 30 minutes
        advance(49 * MINUTE - MILLISECOND).await;
        functions.list(&api, &config).await;
        assert_eq!(api.calls("list_functions"), 33);
        advance(MILLISECOND).await;
        functions.list(&api, &config).await;
        assert_eq!(api.calls("list_functions"), 35);
    }

    #[tokio::test(start_paused = true)]
    async fn counts_only_the_failures_of_a_page_in_a_row() {
        let api = FakeApi::default();
        api.function_pages(pages(3, "ruby3.4"));
        api.delay("list_functions", MINUTE);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");
        for _ in 0..29 {
            functions.list(&api, &test_config()).await;
            advance(MINUTE).await;
        }
        // The second page passes at the 30th try, and then the third page fails once
        api.recover("list_functions");
        api.delay("list_functions", MINUTE);
        functions.list(&api, &test_config()).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");
        functions.list(&api, &test_config()).await;
        api.recover("list_functions");
        advance(MINUTE).await;

        functions.list(&api, &test_config()).await;

        let mut asked = vec![0];
        asked.extend([1; 30]);
        asked.extend([2, 2]);
        assert_eq!(api.pages_asked(), asked);
        assert_eq!(functions.get("function-2"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn waits_a_minute_from_the_time_a_slow_page_failed() {
        let api = FakeApi::default();
        api.function("my-function", runtime("ruby3.4"));
        api.delay("list_functions", 30 * SECOND);
        api.fail("list_functions");
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        // The page failed at 30 seconds, so the listing is not read again before 90 seconds
        advance(59 * SECOND).await;
        functions.list(&api, &test_config()).await;
        assert_eq!(api.calls("list_functions"), 1);
        // An invocation that does not read the listing still has its time for lookups
        functions
            .backfill(&api, &test_config(), "my-function")
            .await;
        assert_eq!(functions.get("my-function"), Some(&runtime("ruby3.4")));

        advance(SECOND).await;
        functions.list(&api, &test_config()).await;
        assert_eq!(api.calls("list_functions"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_the_properties_while_a_later_listing_fails_for_two_hours() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.4"));
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        advance(73 * MINUTE).await;
        api.fail("list_functions");

        for _ in 0..120 {
            functions.list(&api, &test_config()).await;
            advance(MINUTE).await;
        }

        assert_eq!(api.calls("list_functions"), 1 + 120);
        assert_eq!(functions.get("function-0"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn looks_up_a_function_the_complete_listing_does_not_have() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.4"));
        api.function("new-function", runtime("provided.al2023"));
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        functions
            .backfill(&api, &test_config(), "new-function")
            .await;
        functions
            .backfill(&api, &test_config(), "new-function")
            .await;
        functions.backfill(&api, &test_config(), "function-0").await;

        assert_eq!(
            functions.get("new-function"),
            Some(&runtime("provided.al2023"))
        );
        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_a_function_looked_up_while_the_listing_was_read() {
        let api = FakeApi::default();
        api.function_pages(pages(2, "ruby3.4"));
        api.function("new-function", runtime("provided.al2023"));
        api.fail("list_functions");
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        functions
            .backfill(&api, &test_config(), "new-function")
            .await;
        api.recover("list_functions");
        api.delay("list_functions", MINUTE);
        advance(MINUTE).await;

        // Each invocation reads one page, and the second one completes the listing
        functions.list(&api, &test_config()).await;
        functions.list(&api, &test_config()).await;
        functions
            .backfill(&api, &test_config(), "new-function")
            .await;

        assert_eq!(functions.get("function-1"), Some(&runtime("ruby3.4")));
        assert_eq!(
            functions.get("new-function"),
            Some(&runtime("provided.al2023"))
        );
        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn takes_the_properties_of_a_page_over_those_of_an_earlier_lookup() {
        let api = FakeApi::default();
        api.function_pages(pages(3, "ruby3.4"));
        api.function("function-1", runtime("ruby3.3"));
        api.delay("list_functions", MINUTE);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");
        functions.list(&api, &test_config()).await;
        functions.backfill(&api, &test_config(), "function-1").await;
        assert_eq!(functions.get("function-1"), Some(&runtime("ruby3.3")));
        api.recover("list_functions");
        api.delay("list_functions", MINUTE);
        advance(MINUTE).await;

        // The invocation reads the second page, and the listing is not complete yet
        functions.list(&api, &test_config()).await;

        assert_eq!(functions.get("function-1"), Some(&runtime("ruby3.4")));
        assert_eq!(functions.get("function-2"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_a_function_looked_up_while_a_later_listing_was_read() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.4"));
        let config = config_with_a_ttl_of_80_minutes();
        let mut functions = FunctionCache::default();
        functions.list(&api, &config).await;
        advance(80 * MINUTE).await;
        api.function_pages(pages(20, "ruby3.4"));
        api.function("new-function", runtime("provided.al2023"));

        // The first step reads 16 of the 20 pages
        functions.list(&api, &config).await;
        functions.backfill(&api, &config, "new-function").await;
        assert_eq!(
            functions.get("new-function"),
            Some(&runtime("provided.al2023"))
        );
        functions.list(&api, &config).await;
        functions.backfill(&api, &config, "new-function").await;

        assert_eq!(functions.get("function-19"), Some(&runtime("ruby3.4")));
        assert_eq!(
            functions.get("new-function"),
            Some(&runtime("provided.al2023"))
        );
        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn tries_a_failed_lookup_again_only_after_the_next_complete_listing() {
        let api = FakeApi::default();
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        functions
            .backfill(&api, &test_config(), "new-function")
            .await;
        api.function("new-function", runtime("ruby3.4"));

        advance(59 * MINUTE).await;
        functions.list(&api, &test_config()).await;
        functions
            .backfill(&api, &test_config(), "new-function")
            .await;
        assert_eq!(api.calls("get_function"), 1);
        assert_eq!(functions.get("new-function"), None);

        advance(14 * MINUTE).await;
        functions.list(&api, &test_config()).await;
        functions
            .backfill(&api, &test_config(), "new-function")
            .await;
        assert_eq!(api.calls("list_functions"), 2);
        assert_eq!(api.calls("get_function"), 2);
        assert_eq!(functions.get("new-function"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_try_a_failed_lookup_again_while_a_later_listing_is_read() {
        let api = FakeApi::default();
        api.function_pages(pages(1, "ruby3.4"));
        let config = config_with_a_ttl_of_80_minutes();
        let mut functions = FunctionCache::default();
        functions.list(&api, &config).await;
        functions.backfill(&api, &config, "deleted").await;
        advance(80 * MINUTE).await;
        api.function_pages(pages(20, "ruby3.4"));

        // The first step reads 16 of the 20 pages
        functions.list(&api, &config).await;
        functions.backfill(&api, &config, "deleted").await;
        assert_eq!(api.calls("get_function"), 1);

        functions.list(&api, &config).await;
        functions.backfill(&api, &config, "deleted").await;
        assert_eq!(api.calls("get_function"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_try_a_failed_lookup_again_while_no_listing_is_complete() {
        let api = FakeApi::default();
        api.fail("list_functions");
        let mut functions = FunctionCache::default();

        for _ in 0..120 {
            functions.list(&api, &test_config()).await;
            functions.backfill(&api, &test_config(), "deleted").await;
            advance(MINUTE).await;
        }

        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_look_up_a_function_the_first_listing_has_not_reached() {
        let api = FakeApi::default();
        api.function_pages(pages(5, "ruby3.4"));
        api.function("function-4", runtime("ruby3.4"));
        api.delay("list_functions", 20 * SECOND);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        functions.backfill(&api, &test_config(), "function-4").await;

        assert_eq!(api.calls("get_function"), 0);
        assert_eq!(functions.get("function-4"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_look_up_a_function_on_a_page_the_first_listing_has_read() {
        let api = FakeApi::default();
        api.function_pages(pages(2, "ruby3.4"));
        api.function("function-0", runtime("ruby3.4"));
        api.delay("list_functions", MINUTE);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        api.delay("list_functions", Duration::ZERO);
        api.fail("list_functions");
        functions.list(&api, &test_config()).await;

        functions.backfill(&api, &test_config(), "function-0").await;

        assert_eq!(api.pages_asked(), [0, 1]);
        assert_eq!(api.calls("get_function"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn looks_up_a_function_when_the_first_listing_fails() {
        let api = FakeApi::default();
        api.function("my-function", runtime("ruby3.4"));
        api.fail("list_functions");
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        functions
            .backfill(&api, &test_config(), "my-function")
            .await;

        assert_eq!(functions.get("my-function"), Some(&runtime("ruby3.4")));
    }

    #[tokio::test(start_paused = true)]
    async fn stops_the_lookups_of_an_invocation_after_60_seconds() {
        let api = FakeApi::default();
        api.fail("list_functions");
        // A lookup that finds the function and one that fails take time alike
        api.function("a", runtime("ruby3.4"));
        api.function("c", runtime("ruby3.4"));
        api.delay("get_function", 25 * SECOND);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        for name in ["a", "b", "c", "d"] {
            functions.backfill(&api, &test_config(), name).await;
        }

        // The lookups start at 0, 25 and 50 seconds. The fourth one would start at 75 seconds.
        assert_eq!(api.calls("get_function"), 3);

        // The next invocation has its own 60 seconds
        functions.list(&api, &test_config()).await;
        functions.backfill(&api, &test_config(), "d").await;
        assert_eq!(api.calls("get_function"), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn starts_a_lookup_one_second_before_the_60_seconds() {
        let api = FakeApi::default();
        api.fail("list_functions");
        api.delay("get_function", 59 * SECOND);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        for name in ["a", "b", "c"] {
            functions.backfill(&api, &test_config(), name).await;
        }

        // The lookups start at 0 and 59 seconds. The third one would start at 118 seconds.
        assert_eq!(api.calls("get_function"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn shares_the_60_seconds_between_a_listing_that_fails_and_the_lookups() {
        let api = FakeApi::default();
        api.fail("list_functions");
        api.delay("list_functions", 30 * SECOND);
        api.delay("get_function", 25 * SECOND);
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;

        for name in ["a", "b", "c"] {
            functions.backfill(&api, &test_config(), name).await;
        }

        // The lookups start at 30 and 55 seconds. The third one would start at 80 seconds.
        assert_eq!(api.calls("get_function"), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_count_the_other_work_of_the_invocation_in_the_60_seconds() {
        let api = FakeApi::default();
        api.function("new-function", runtime("ruby3.4"));
        let mut functions = FunctionCache::default();
        functions.list(&api, &test_config()).await;
        // The listings of other services take a minute in the same invocation
        advance(61 * SECOND).await;

        functions
            .backfill(&api, &test_config(), "new-function")
            .await;

        assert_eq!(functions.get("new-function"), Some(&runtime("ruby3.4")));
    }

    #[test]
    fn spreads_an_interval_over_a_fifth_of_it() {
        assert_eq!(spread(60 * MINUTE, 0), 60 * MINUTE);
        assert_eq!(spread(60 * MINUTE, 500), 66 * MINUTE);
        assert_eq!(
            spread(60 * MINUTE, 999),
            71 * MINUTE + Duration::from_millis(59_280)
        );
    }

    #[test]
    fn picks_a_new_random_number_below_1000_at_each_call() {
        let numbers: Vec<u32> = (0..200).map(|_| random()).collect();

        assert!(numbers.iter().all(|n| *n < 1000));
        assert!(numbers.iter().any(|n| *n != numbers[0]));
    }
}
