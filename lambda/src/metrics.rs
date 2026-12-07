//! Enriches CloudWatch Metric Stream records with the tags and properties of the resource they
//! measure. Each Firehose record is newline-delimited JSON, one metric per line. Tags come from the
//! Resource Groups Tagging API; properties (instance type, engine, runtime, ...) for EC2, EBS and
//! RDS come from bulk listings cached in memory, with one-off lookups for resources the listing
//! missed, while Lambda functions are fetched on demand per function name and cached in memory.

use std::collections::HashMap;
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::Value;

use crate::config::Config;
use crate::firehose::{Event, InputRecord, OutputRecord, Response};
use crate::tags::{TagApi, TagCache, add_tags, unique};
use crate::{Error, Fields};

/// After a listing fails, or a lookup fails with an error that can pass, it is not retried for this
/// long, to avoid a retry storm.
const ERROR_TTL: Duration = Duration::from_secs(60);
/// When this many lookups in a row fail with an error that can pass, the API throttles or does not
/// answer, and the lookups of the invocation stop. Fewer are the errors of single functions.
const TRANSIENT_ERRORS_IN_A_ROW: u32 = 3;
/// Time budget per Firehose invocation for uncached Lambda `GetFunction` lookups.
const FUNCTION_LOOKUP_BUDGET: Duration = Duration::from_secs(30);
/// The properties of a Lambda function change only when it is deployed, and every refresh costs a
/// `GetFunction` call. They are cached for at least this long.
const FUNCTION_TTL: Duration = Duration::from_secs(3600);
/// A Lambda function that no metric has named for this long is removed from the cache.
/// A function with a metric every few hours keeps its properties while its refresh fails.
const UNUSED_FOR: Duration = Duration::from_secs(24 * 3600);

/// Each call returns `(resource id, properties)` pairs. `id: None` lists every running instance,
/// in-use volume or DB instance; `Some` looks up that one resource.
pub trait MetricsApi: TagApi {
    fn describe_instances(
        &self,
        id: Option<&str>,
    ) -> impl Future<Output = Result<Vec<(String, Fields)>, Error>> + Send;
    fn describe_volumes(
        &self,
        id: Option<&str>,
    ) -> impl Future<Output = Result<Vec<(String, Fields)>, Error>> + Send;
    fn describe_db_instances(
        &self,
        id: Option<&str>,
    ) -> impl Future<Output = Result<Vec<(String, Fields)>, Error>> + Send;
    /// Returns `Ok(None)` when AWS reports `ResourceNotFoundException`.
    fn get_function(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Fields>, LookupError>> + Send;
}

/// Why the lookup of a function failed.
#[derive(Debug)]
pub struct LookupError {
    pub error: Error,
    /// Throttling, a server fault and no answer can pass. Any other error, such as a denied
    /// permission, stays until someone changes the account.
    pub transient: bool,
}

/// Properties by resource id. A failed one-off lookup caches empty properties, so it is not repeated.
#[derive(Default)]
pub struct PropertyCache {
    pub items: HashMap<String, Fields>,
    pub loaded: bool,
    pub expires: Option<Instant>,
}

impl PropertyCache {
    fn fresh(&self) -> bool {
        self.loaded && self.expires.is_some_and(|expires| expires > Instant::now())
    }
}

/// Lambda properties cached per function name, each with its own expiry.
#[derive(Default)]
pub struct FunctionCache {
    entries: HashMap<String, FunctionEntry>,
}

struct FunctionEntry {
    properties: Fields,
    /// The function is looked up again after this time.
    expires: Instant,
    /// When the last lookup failed, `None` after a lookup that succeeded.
    failed: Option<Instant>,
    /// When a metric last named the function.
    used: Instant,
}

impl FunctionCache {
    /// Whether the function is cached and has not expired.
    fn fresh(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|entry| entry.expires > Instant::now())
    }

    /// The cached properties of a function, also after they expired: its metrics keep them while a
    /// refresh waits or fails.
    fn properties(&self, name: &str) -> Option<&Fields> {
        self.entries.get(name).map(|entry| &entry.properties)
    }

    fn failed(&self, name: &str) -> Option<Instant> {
        self.entries.get(name)?.failed
    }

    /// Notes that metrics name these functions now, and removes every function that no metric has
    /// named for `UNUSED_FOR`.
    fn evict_unused(&mut self, names: &[String]) {
        let now = Instant::now();
        for name in names {
            if let Some(entry) = self.entries.get_mut(name) {
                entry.used = now;
            }
        }
        self.entries
            .retain(|_, entry| entry.used + UNUSED_FOR > now);
    }

    pub fn insert(&mut self, name: String, properties: Fields, expires: Instant) {
        self.entries.insert(
            name,
            FunctionEntry {
                properties,
                expires,
                failed: None,
                used: Instant::now(),
            },
        );
    }

    /// Keeps the properties the function has, and sets when it is looked up again.
    fn record_error(&mut self, name: &str, expires: Instant) {
        let entry = self
            .entries
            .entry(name.to_string())
            .or_insert_with(|| FunctionEntry {
                properties: Fields::new(),
                expires,
                failed: None,
                used: Instant::now(),
            });
        entry.expires = expires;
        entry.failed = Some(Instant::now());
    }
}

pub struct MetricsEnrichment {
    pub config: Config,
    pub tags: TagCache,
    /// Instances and volumes are listed together and share `loaded` and `expires`, kept on `instances`.
    pub instances: PropertyCache,
    pub volumes: PropertyCache,
    pub db_instances: PropertyCache,
    pub functions: FunctionCache,
    pub function_lookup_budget: Duration,
}

enum Decoded {
    Done(OutputRecord),
    Enrich {
        record: InputRecord,
        metrics: Vec<(Fields, Option<String>)>,
    },
}

impl MetricsEnrichment {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            tags: TagCache::new(),
            instances: PropertyCache::default(),
            volumes: PropertyCache::default(),
            db_instances: PropertyCache::default(),
            functions: FunctionCache::default(),
            function_lookup_budget: FUNCTION_LOOKUP_BUDGET,
        }
    }

    pub async fn handle(&mut self, api: &impl MetricsApi, event: Event) -> Response {
        self.config
            .log(format!("Invoked with {} records", event.records.len()));
        let decoded: Vec<Decoded> = event
            .records
            .into_iter()
            .map(|record| self.decode(record))
            .collect();

        // The function lookups can take seconds. They run before the tag lookups, so that a tag
        // that expires meanwhile is fetched again.
        let functions = unique(decoded.iter().flat_map(|d| {
            match d {
                Decoded::Enrich { metrics, .. } => metrics
                    .iter()
                    .map(|(metric, _)| function_name(metric))
                    .collect(),
                Decoded::Done(_) => Vec::new(),
            }
        }));
        self.prefetch_functions(api, &functions).await;

        let arns = unique(decoded.iter().flat_map(|d| match d {
            Decoded::Enrich { metrics, .. } => metrics.iter().map(|(_, arn)| arn.clone()).collect(),
            Decoded::Done(_) => Vec::new(),
        }));
        self.config
            .log(format!("Fetching tags for {} unique ARNs", arns.len()));
        self.tags.prefetch(api, &arns, &self.config).await;

        let mut records = Vec::with_capacity(decoded.len());
        for d in decoded {
            records.push(match d {
                Decoded::Done(output) => output,
                Decoded::Enrich { record, metrics } => {
                    let mut lines = String::new();
                    for (mut metric, arn) in metrics {
                        self.enrich_record(api, &mut metric, arn.as_deref()).await;
                        lines.push_str(&Value::Object(metric).to_string());
                        lines.push('\n');
                    }
                    OutputRecord::ok(&record.record_id, BASE64.encode(lines))
                }
            });
        }
        Response { records }
    }

    fn decode(&self, record: InputRecord) -> Decoded {
        let raw = match BASE64.decode(&record.data) {
            Ok(raw) => raw,
            Err(e) => {
                self.config
                    .log(format!("Passing record {} through: {e}", record.record_id));
                return Decoded::Done(OutputRecord::unchanged(&record));
            }
        };
        let mut metrics = Vec::new();
        for line in raw.split(|b| *b == b'\n') {
            if line.iter().all(|b| b.is_ascii_whitespace() || *b == 0) {
                continue;
            }
            match serde_json::from_slice::<Value>(line) {
                Ok(Value::Object(metric)) => {
                    let arn = extract_resource_arn(&self.config, &metric);
                    metrics.push((metric, arn));
                }
                Ok(_) => {
                    self.config.log(format!(
                        "Passing record {} through: a line is not a JSON object",
                        record.record_id
                    ));
                    return Decoded::Done(OutputRecord::unchanged(&record));
                }
                // A line that isn't JSON is left out, as CloudWatch never sends one
                Err(e) => self.config.log(format!("JSON parse error: {e}")),
            }
        }
        if metrics.is_empty() {
            return Decoded::Done(OutputRecord::unchanged(&record));
        }
        Decoded::Enrich { record, metrics }
    }

    /// Adds `tags` with the common ones as top-level fields, and the resource's `properties`.
    pub async fn enrich_record(
        &mut self,
        api: &impl MetricsApi,
        metric: &mut Fields,
        arn: Option<&str>,
    ) {
        add_tags(metric, self.tags.get(arn));
        if let Some(properties) = self
            .properties_for_metric(api, metric)
            .await
            .filter(|p| !p.is_empty())
        {
            metric.insert("properties".to_string(), Value::Object(properties));
        }
    }

    pub async fn properties_for_metric(
        &mut self,
        api: &impl MetricsApi,
        metric: &Fields,
    ) -> Option<Fields> {
        let namespace = metric
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or("");
        let dimension = |name: &str| {
            metric
                .get("dimensions")
                .and_then(|d| d.get(name))
                .and_then(Value::as_str)
                .map(String::from)
        };
        match namespace {
            "AWS/EC2" => {
                let id = dimension("InstanceId")?;
                self.load_ec2(api).await;
                self.backfill_instance(api, &id).await;
                self.instances.items.get(&id).cloned()
            }
            "AWS/EBS" => {
                let id = dimension("VolumeId")?;
                self.load_ec2(api).await;
                self.backfill_volume(api, &id).await;
                self.volumes.items.get(&id).cloned()
            }
            "AWS/RDS" => {
                let id = dimension("DBInstanceIdentifier")?;
                self.load_rds(api).await;
                self.backfill_db_instance(api, &id).await;
                self.db_instances.items.get(&id).cloned()
            }
            // Fetched before the records are enriched, see `prefetch_functions`
            "AWS/Lambda" => self.functions.properties(&function_name(metric)?).cloned(),
            _ => None,
        }
    }

    /// Lists running instances and in-use volumes, replacing the caches only when both succeed.
    pub async fn load_ec2(&mut self, api: &impl MetricsApi) {
        if self.instances.fresh() {
            return;
        }
        self.config.log("Loading EC2 instances and EBS volumes");
        let listed = async {
            Ok::<_, Error>((
                api.describe_instances(None).await?,
                api.describe_volumes(None).await?,
            ))
        };
        match listed.await {
            Ok((instances, volumes)) => {
                self.config.log(format!(
                    "Cached {} EC2 instances, {} EBS volumes",
                    instances.len(),
                    volumes.len()
                ));
                self.instances.items = instances.into_iter().collect();
                self.volumes.items = volumes.into_iter().collect();
                self.instances.expires = Some(Instant::now() + self.config.cache_ttl);
            }
            Err(e) => {
                self.config
                    .log(format!("Error loading EC2 properties: {e}"));
                self.instances.expires = Some(Instant::now() + ERROR_TTL);
            }
        }
        self.instances.loaded = true;
    }

    pub async fn load_rds(&mut self, api: &impl MetricsApi) {
        let config = self.config.clone();
        load(
            &mut self.db_instances,
            &config,
            "RDS instances",
            api.describe_db_instances(None),
        )
        .await;
    }

    pub async fn backfill_instance(&mut self, api: &impl MetricsApi, id: &str) {
        let config = self.config.clone();
        backfill(&mut self.instances, &config, id, |id| {
            api.describe_instances(Some(id))
        })
        .await;
    }

    pub async fn backfill_volume(&mut self, api: &impl MetricsApi, id: &str) {
        let config = self.config.clone();
        backfill(&mut self.volumes, &config, id, |id| {
            api.describe_volumes(Some(id))
        })
        .await;
    }

    pub async fn backfill_db_instance(&mut self, api: &impl MetricsApi, id: &str) {
        let config = self.config.clone();
        backfill(&mut self.db_instances, &config, id, |id| {
            api.describe_db_instances(Some(id))
        })
        .await;
    }

    /// Looks up every function that is not cached or has expired, one at a time, until the lookup
    /// budget of the invocation runs out or `TRANSIENT_ERRORS_IN_A_ROW` lookups in a row fail with
    /// an error that can pass. The functions left keep what the cache has, and a later invocation
    /// looks them up.
    pub async fn prefetch_functions(&mut self, api: &impl MetricsApi, names: &[String]) {
        self.functions.evict_unused(names);
        let mut due: Vec<&String> = names
            .iter()
            .filter(|name| !self.functions.fresh(name))
            .collect();
        // A function whose last lookup failed waits for the others, the latest failure last. A
        // function that keeps failing then moves behind the ones that can answer.
        due.sort_by_key(|name| self.functions.failed(name));
        let deadline = Instant::now() + self.function_lookup_budget;
        let mut transient_in_a_row = 0;
        for name in due {
            if Instant::now() >= deadline {
                self.config
                    .log("Lookup budget reached, the other functions wait for a later invocation");
                return;
            }
            self.config
                .log(format!("Fetching Lambda function properties for {name}"));
            match api.get_function(name).await {
                Ok(Some(properties)) => self.functions.insert(
                    name.clone(),
                    properties,
                    Instant::now() + spread(self.config.cache_ttl.max(FUNCTION_TTL), name),
                ),
                // A function that does not exist is cached empty, and looked up again sooner
                Ok(None) => self.functions.insert(
                    name.clone(),
                    Fields::new(),
                    Instant::now() + spread(self.config.cache_ttl, name),
                ),
                Err(e) => {
                    self.config.log(format!(
                        "Error fetching Lambda function {name}: {}",
                        e.error
                    ));
                    // An error that stays must not cost a call per function every minute
                    let retry_after = if e.transient {
                        ERROR_TTL
                    } else {
                        spread(self.config.cache_ttl.max(ERROR_TTL), name)
                    };
                    self.functions
                        .record_error(name, Instant::now() + retry_after);
                    if e.transient {
                        transient_in_a_row += 1;
                        // More lookups would fail the same way, and the batch would wait for them
                        if transient_in_a_row == TRANSIENT_ERRORS_IN_A_ROW {
                            self.config
                                .log("The other functions wait for a later invocation");
                            return;
                        }
                        continue;
                    }
                }
            }
            transient_in_a_row = 0;
        }
    }
}

/// The cache TTL of one function: `ttl` plus up to a fifth of it, by a hash of the name. Functions
/// cached in the same invocation then expire at different times, so one later invocation does not
/// look all of them up again.
fn spread(ttl: Duration, name: &str) -> Duration {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    ttl + ttl.mul_f64((hasher.finish() % 1000) as f64 / 5000.0)
}

/// The function an `AWS/Lambda` metric measures. A metric of the whole account has none.
fn function_name(metric: &Fields) -> Option<String> {
    if metric.get("namespace").and_then(Value::as_str) != Some("AWS/Lambda") {
        return None;
    }
    metric
        .get("dimensions")?
        .get("FunctionName")?
        .as_str()
        .map(String::from)
}

/// Replaces the cache with a fresh listing, unless it is still fresh. On error the old entries stay.
async fn load(
    cache: &mut PropertyCache,
    config: &Config,
    what: &str,
    listing: impl Future<Output = Result<Vec<(String, Fields)>, Error>>,
) {
    if cache.fresh() {
        return;
    }
    config.log(format!("Loading {what}"));
    match listing.await {
        Ok(items) => {
            config.log(format!("Cached {} {what}", items.len()));
            cache.items = items.into_iter().collect();
            cache.expires = Some(Instant::now() + config.cache_ttl);
        }
        Err(e) => {
            config.log(format!("Error loading {what}: {e}"));
            cache.expires = Some(Instant::now() + ERROR_TTL);
        }
    }
    cache.loaded = true;
}

/// Looks up one resource the listing missed. A failure caches empty properties.
async fn backfill<'a, F, Fut>(cache: &mut PropertyCache, config: &Config, id: &'a str, lookup: F)
where
    F: FnOnce(&'a str) -> Fut,
    Fut: Future<Output = Result<Vec<(String, Fields)>, Error>>,
{
    if cache.items.contains_key(id) {
        return;
    }
    config.log(format!("Backfilling {id}"));
    match lookup(id).await {
        Ok(found) => cache.items.extend(found),
        Err(e) => {
            config.log(format!("Error backfilling {id}: {e}"));
            cache.items.insert(id.to_string(), Fields::new());
        }
    }
}

/// The ARN of the resource a metric measures, from the dimension its namespace uses.
pub fn extract_resource_arn(config: &Config, metric: &Fields) -> Option<String> {
    let namespace = metric
        .get("namespace")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dimension = |name: &str| {
        metric
            .get("dimensions")
            .and_then(|d| d.get(name))
            .and_then(Value::as_str)
    };
    let Config {
        region, account_id, ..
    } = config;
    let arn = match namespace {
        "AWS/EC2" => dimension("InstanceId")
            .map(|id| format!("arn:aws:ec2:{region}:{account_id}:instance/{id}")),
        "AWS/RDS" => dimension("DBInstanceIdentifier")
            .map(|id| format!("arn:aws:rds:{region}:{account_id}:db:{id}")),
        "AWS/Lambda" => dimension("FunctionName")
            .map(|name| format!("arn:aws:lambda:{region}:{account_id}:function:{name}")),
        "AWS/DynamoDB" => dimension("TableName")
            .map(|name| format!("arn:aws:dynamodb:{region}:{account_id}:table/{name}")),
        "AWS/SQS" => {
            dimension("QueueName").map(|name| format!("arn:aws:sqs:{region}:{account_id}:{name}"))
        }
        "AWS/SNS" => {
            dimension("TopicName").map(|name| format!("arn:aws:sns:{region}:{account_id}:{name}"))
        }
        "AWS/S3" => dimension("BucketName").map(|name| format!("arn:aws:s3:::{name}")),
        "AWS/EBS" => {
            dimension("VolumeId").map(|id| format!("arn:aws:ec2:{region}:{account_id}:volume/{id}"))
        }
        "AWS/ELB" | "AWS/ApplicationELB" | "AWS/NetworkELB" => dimension("LoadBalancer")
            .or_else(|| dimension("LoadBalancerName"))
            .map(|name| {
                format!("arn:aws:elasticloadbalancing:{region}:{account_id}:loadbalancer/{name}")
            }),
        _ => None,
    };
    if arn.is_none() {
        config.log(format!("No ARN extracted for namespace {namespace}"));
    }
    arn
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::test_config;
    use crate::fake::{FakeApi, fields};

    fn metric(value: Value) -> Fields {
        value.as_object().unwrap().clone()
    }

    fn fresh(items: &[(&str, Fields)]) -> PropertyCache {
        PropertyCache {
            items: items
                .iter()
                .map(|(id, p)| (id.to_string(), p.clone()))
                .collect(),
            loaded: true,
            expires: Some(Instant::now() + Duration::from_secs(600)),
        }
    }

    #[tokio::test]
    async fn loads_running_instances_and_in_use_volumes() {
        let api = FakeApi::default();
        api.instances(
            None,
            vec![(
                "i-1234567890abcdef0".to_string(),
                fields(&[("InstanceType", "t3.micro")]),
            )],
        );
        api.volumes(
            None,
            vec![(
                "vol-1234567890abcdef0".to_string(),
                fields(&[("VolumeType", "gp3")]),
            )],
        );
        let mut enrichment = MetricsEnrichment::new(test_config());

        enrichment.load_ec2(&api).await;

        assert!(enrichment.instances.loaded);
        assert_eq!(
            enrichment.instances.items["i-1234567890abcdef0"],
            fields(&[("InstanceType", "t3.micro")])
        );
        assert_eq!(
            enrichment.volumes.items["vol-1234567890abcdef0"],
            fields(&[("VolumeType", "gp3")])
        );
    }

    #[tokio::test]
    async fn sets_a_short_ttl_when_loading_fails() {
        let api = FakeApi::default();
        api.fail("describe_instances");
        let mut enrichment = MetricsEnrichment::new(test_config());

        enrichment.load_ec2(&api).await;

        assert!(enrichment.instances.loaded);
        let left = enrichment.instances.expires.unwrap() - Instant::now();
        assert!(
            left > Duration::from_secs(55) && left <= Duration::from_secs(60),
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn does_not_reload_a_fresh_listing() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.instances = fresh(&[]);

        enrichment.load_ec2(&api).await;

        assert_eq!(api.calls("describe_instances"), 0);
    }

    #[tokio::test]
    async fn caches_a_backfilled_instance() {
        let api = FakeApi::default();
        api.instances(
            Some("i-newinstance"),
            vec![(
                "i-newinstance".to_string(),
                fields(&[("InstanceType", "t3.small")]),
            )],
        );
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.instances = fresh(&[]);

        enrichment.backfill_instance(&api, "i-newinstance").await;

        assert_eq!(
            enrichment.instances.items["i-newinstance"],
            fields(&[("InstanceType", "t3.small")])
        );
    }

    #[tokio::test]
    async fn caches_empty_properties_when_a_backfill_fails() {
        let api = FakeApi::default();
        api.fail("describe_instances");
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.instances = fresh(&[]);

        enrichment.backfill_instance(&api, "i-terminated").await;

        assert_eq!(enrichment.instances.items["i-terminated"], Fields::new());
    }

    #[tokio::test]
    async fn does_not_refetch_cached_instances() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.instances = fresh(&[("i-cached", fields(&[("InstanceType", "t3.large")]))]);

        enrichment.backfill_instance(&api, "i-cached").await;

        assert_eq!(api.calls("describe_instances"), 0);
    }

    /// Prefetches the function of the metric as `handle` does, then returns the properties the
    /// metric gets.
    async fn function_properties(
        enrichment: &mut MetricsEnrichment,
        api: &FakeApi,
        record: &Fields,
    ) -> Option<Fields> {
        let names = unique([function_name(record)]);
        enrichment.prefetch_functions(api, &names).await;
        enrichment.properties_for_metric(api, record).await
    }

    /// Moves every time the function cache holds into the past, as if `time` had passed.
    fn pass(enrichment: &mut MetricsEnrichment, time: Duration) {
        for entry in enrichment.functions.entries.values_mut() {
            entry.expires -= time;
            entry.failed = entry.failed.map(|failed| failed - time);
            entry.used -= time;
        }
    }

    #[tokio::test]
    async fn fetches_and_caches_function_properties_on_demand() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "provided.al2023")]));
        let mut enrichment = MetricsEnrichment::new(test_config());
        let record = metric(
            json!({ "namespace": "AWS/Lambda", "dimensions": { "FunctionName": "my-function" } }),
        );

        let first = function_properties(&mut enrichment, &api, &record).await;
        let second = function_properties(&mut enrichment, &api, &record).await;

        assert_eq!(first, Some(fields(&[("Runtime", "provided.al2023")])));
        assert_eq!(second, Some(fields(&[("Runtime", "provided.al2023")])));
        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test]
    async fn refreshes_expired_function_properties() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "provided.al2023")]));
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.functions.insert(
            "my-function".to_string(),
            fields(&[("Runtime", "ruby3.3")]),
            Instant::now() - Duration::from_secs(1),
        );
        let record = metric(
            json!({ "namespace": "AWS/Lambda", "dimensions": { "FunctionName": "my-function" } }),
        );

        let properties = function_properties(&mut enrichment, &api, &record).await;

        assert_eq!(properties, Some(fields(&[("Runtime", "provided.al2023")])));
        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test]
    async fn caches_function_lookup_errors_for_error_ttl_and_recovers() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "provided.al2023")]));
        api.fail("get_function");
        let mut enrichment = MetricsEnrichment::new(test_config());
        let record = metric(
            json!({ "namespace": "AWS/Lambda", "dimensions": { "FunctionName": "my-function" } }),
        );

        assert_eq!(
            function_properties(&mut enrichment, &api, &record).await,
            Some(Fields::new())
        );
        let left = enrichment.functions.entries["my-function"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(55) && left <= Duration::from_secs(60),
            "{left:?}"
        );

        assert_eq!(
            function_properties(&mut enrichment, &api, &record).await,
            Some(Fields::new())
        );
        assert_eq!(api.calls("get_function"), 1);

        enrichment.functions.insert(
            "my-function".to_string(),
            Fields::new(),
            Instant::now() - Duration::from_secs(1),
        );
        api.recover("get_function");
        assert_eq!(
            function_properties(&mut enrichment, &api, &record).await,
            Some(fields(&[("Runtime", "provided.al2023")]))
        );
        assert_eq!(api.calls("get_function"), 2);
    }

    #[tokio::test]
    async fn stops_the_function_lookups_of_an_invocation_after_three_transient_errors_in_a_row() {
        let api = FakeApi::default();
        api.fail("get_function");
        let mut enrichment = MetricsEnrichment::new(test_config());
        let names = ["fn-1", "fn-2", "fn-3", "fn-4"].map(String::from);

        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 3);
    }

    #[tokio::test]
    async fn goes_on_with_the_function_lookups_while_some_of_them_get_an_answer() {
        let api = FakeApi::default();
        let names = [
            "broken-1",
            "broken-2",
            "healthy-1",
            "broken-3",
            "broken-4",
            "healthy-2",
        ]
        .map(String::from);
        for name in names.iter().filter(|name| name.starts_with("broken")) {
            api.fail_function(name);
        }
        api.function("healthy-1", fields(&[("Runtime", "nodejs22.x")]));
        api.function("healthy-2", fields(&[("Runtime", "python3.13")]));
        let mut enrichment = MetricsEnrichment::new(test_config());

        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 6);
        assert_eq!(
            enrichment.functions.properties("healthy-1"),
            Some(&fields(&[("Runtime", "nodejs22.x")]))
        );
        assert_eq!(
            enrichment.functions.properties("healthy-2"),
            Some(&fields(&[("Runtime", "python3.13")]))
        );
    }

    #[tokio::test]
    async fn goes_on_with_the_function_lookups_after_errors_that_stay() {
        let api = FakeApi::default();
        api.deny_function_lookups();
        let mut enrichment = MetricsEnrichment::new(test_config());
        let names = ["fn-1", "fn-2", "fn-3", "fn-4"].map(String::from);

        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 4);
    }

    #[tokio::test]
    async fn counts_the_transient_errors_from_zero_after_an_error_that_stays() {
        let api = FakeApi::default();
        let names = [
            "broken-1", "broken-2", "denied", "broken-3", "broken-4", "healthy",
        ]
        .map(String::from);
        for name in names.iter().filter(|name| name.starts_with("broken")) {
            api.fail_function(name);
        }
        api.deny_function("denied");
        api.function("healthy", fields(&[("Runtime", "nodejs22.x")]));
        let mut enrichment = MetricsEnrichment::new(test_config());

        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 6);
        assert_eq!(
            enrichment.functions.properties("healthy"),
            Some(&fields(&[("Runtime", "nodejs22.x")]))
        );
    }

    #[tokio::test]
    async fn looks_up_a_function_that_never_failed_before_the_ones_whose_last_lookup_failed() {
        let api = FakeApi::default();
        let names = ["broken-1", "broken-2", "broken-3", "healthy"].map(String::from);
        for name in &names[..3] {
            api.fail_function(name);
        }
        api.function("healthy", fields(&[("Runtime", "nodejs22.x")]));
        let mut enrichment = MetricsEnrichment::new(test_config());

        // The first invocation stops before `healthy`
        enrichment.prefetch_functions(&api, &names).await;
        pass(&mut enrichment, Duration::from_secs(61));
        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 7);
        assert_eq!(
            enrichment.functions.properties("healthy"),
            Some(&fields(&[("Runtime", "nodejs22.x")]))
        );
    }

    #[tokio::test]
    async fn looks_up_the_function_with_the_latest_failure_last() {
        let api = FakeApi::default();
        api.function("recovered", fields(&[("Runtime", "nodejs22.x")]));
        api.fail("get_function");
        let mut enrichment = MetricsEnrichment::new(test_config());
        let names = ["broken-1", "broken-2", "broken-3", "recovered"].map(String::from);
        // The lookup of `recovered` fails first, the lookups of the three others a second later
        enrichment.prefetch_functions(&api, &names[3..]).await;
        pass(&mut enrichment, Duration::from_secs(1));
        enrichment.prefetch_functions(&api, &names[..3]).await;
        pass(&mut enrichment, Duration::from_secs(61));
        assert_eq!(api.calls("get_function"), 4);
        api.recover("get_function");
        for name in &names[..3] {
            api.fail_function(name);
        }

        // `recovered` has the oldest failure, so it is looked up before the three others stop
        // the lookups
        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 8);
        assert_eq!(
            enrichment.functions.properties("recovered"),
            Some(&fields(&[("Runtime", "nodejs22.x")]))
        );
    }

    #[tokio::test]
    async fn does_not_repeat_a_denied_function_lookup_before_the_cache_ttl() {
        let api = FakeApi::default();
        api.deny_function_lookups();
        let mut enrichment = MetricsEnrichment::new(test_config());
        let names = ["my-function".to_string()];

        enrichment.prefetch_functions(&api, &names).await;
        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 1);
        let left = enrichment.functions.entries["my-function"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(595) && left <= Duration::from_secs(720),
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn waits_a_minute_after_a_denied_function_lookup_when_the_cache_ttl_is_shorter() {
        let api = FakeApi::default();
        api.deny_function_lookups();
        let mut config = test_config();
        config.cache_ttl = Duration::ZERO;
        let mut enrichment = MetricsEnrichment::new(config);
        let names = ["my-function".to_string()];

        enrichment.prefetch_functions(&api, &names).await;
        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 1);
        let left = enrichment.functions.entries["my-function"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(55) && left <= Duration::from_secs(72),
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn keeps_stale_function_properties_when_refresh_fails() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "nodejs22.x")]));
        api.fail("get_function");
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.functions.insert(
            "my-function".to_string(),
            fields(&[("Runtime", "provided.al2023")]),
            Instant::now() - Duration::from_secs(1),
        );
        let record = metric(
            json!({ "namespace": "AWS/Lambda", "dimensions": { "FunctionName": "my-function" } }),
        );

        assert_eq!(
            function_properties(&mut enrichment, &api, &record).await,
            Some(fields(&[("Runtime", "provided.al2023")]))
        );
        let left = enrichment.functions.entries["my-function"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(55) && left <= Duration::from_secs(60),
            "{left:?}"
        );
        assert_eq!(
            function_properties(&mut enrichment, &api, &record).await,
            Some(fields(&[("Runtime", "provided.al2023")]))
        );
        assert_eq!(api.calls("get_function"), 1);

        enrichment.functions.insert(
            "my-function".to_string(),
            fields(&[("Runtime", "provided.al2023")]),
            Instant::now() - Duration::from_secs(1),
        );
        api.recover("get_function");
        assert_eq!(
            function_properties(&mut enrichment, &api, &record).await,
            Some(fields(&[("Runtime", "nodejs22.x")]))
        );
        assert_eq!(api.calls("get_function"), 2);
    }

    #[tokio::test]
    async fn clears_stale_properties_when_function_is_deleted() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.functions.insert(
            "deleted-fn".to_string(),
            fields(&[("Runtime", "provided.al2023")]),
            Instant::now() - Duration::from_secs(1),
        );
        let mut payload = metric(
            json!({ "namespace": "AWS/Lambda", "dimensions": { "FunctionName": "deleted-fn" } }),
        );
        let names = ["deleted-fn".to_string()];

        enrichment.prefetch_functions(&api, &names).await;
        enrichment.enrich_record(&api, &mut payload, None).await;

        assert!(!payload.contains_key("properties"));
        let left = enrichment.functions.entries["deleted-fn"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(595) && left <= Duration::from_secs(720),
            "{left:?}"
        );
        enrichment.prefetch_functions(&api, &names).await;
        assert_eq!(api.calls("get_function"), 1);
    }

    #[tokio::test]
    async fn removes_a_function_that_no_metric_named_for_a_day() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        let properties = fields(&[("Runtime", "provided.al2023")]);
        for (name, seconds_ago) in [
            ("idle", 86_401),
            ("idle-for-less", 86_300),
            ("active", 86_401),
        ] {
            enrichment.functions.insert(
                name.to_string(),
                properties.clone(),
                Instant::now() + Duration::from_secs(600),
            );
            enrichment.functions.entries.get_mut(name).unwrap().used =
                Instant::now() - Duration::from_secs(seconds_ago);
        }

        enrichment
            .prefetch_functions(&api, &["active".to_string()])
            .await;

        assert_eq!(enrichment.functions.properties("idle"), None);
        assert_eq!(
            enrichment.functions.properties("idle-for-less"),
            Some(&properties)
        );
        assert_eq!(enrichment.functions.properties("active"), Some(&properties));
    }

    #[tokio::test]
    async fn keeps_the_properties_of_a_function_with_a_metric_every_two_hours() {
        let api = FakeApi::default();
        api.function("every-two-hours", fields(&[("Runtime", "nodejs22.x")]));
        let mut enrichment = MetricsEnrichment::new(test_config());
        let names = ["every-two-hours".to_string()];
        enrichment.prefetch_functions(&api, &names).await;
        api.fail("get_function");

        // Two hours of invocations a minute apart, none with a metric of the function
        for _ in 0..120 {
            pass(&mut enrichment, Duration::from_secs(60));
            enrichment.prefetch_functions(&api, &[]).await;
        }
        enrichment.prefetch_functions(&api, &names).await;

        assert_eq!(api.calls("get_function"), 2);
        assert_eq!(
            enrichment.functions.properties("every-two-hours"),
            Some(&fields(&[("Runtime", "nodejs22.x")]))
        );
    }

    #[tokio::test]
    async fn keeps_the_properties_of_a_function_whose_refresh_fails_for_hours() {
        let api = FakeApi::default();
        api.fail("get_function");
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.functions.insert(
            "my-function".to_string(),
            fields(&[("Runtime", "provided.al2023")]),
            Instant::now() - Duration::from_secs(1),
        );
        let names = ["my-function".to_string()];

        // An invocation every minute for two hours, and no lookup succeeds
        for _ in 0..120 {
            enrichment.prefetch_functions(&api, &names).await;
            pass(&mut enrichment, Duration::from_secs(60));
        }

        assert_eq!(api.calls("get_function"), 120);
        assert_eq!(
            enrichment.functions.properties("my-function"),
            Some(&fields(&[("Runtime", "provided.al2023")]))
        );
    }

    #[tokio::test]
    async fn caches_function_properties_for_an_hour_and_up_to_a_fifth_more() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "provided.al2023")]));
        let mut enrichment = MetricsEnrichment::new(test_config());

        enrichment
            .prefetch_functions(&api, &["my-function".to_string()])
            .await;

        let left = enrichment.functions.entries["my-function"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(3595) && left <= Duration::from_secs(4320),
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn caches_function_properties_for_a_cache_ttl_of_over_an_hour() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "provided.al2023")]));
        let mut config = test_config();
        config.cache_ttl = Duration::from_secs(7200);
        let mut enrichment = MetricsEnrichment::new(config);

        enrichment
            .prefetch_functions(&api, &["my-function".to_string()])
            .await;

        let left = enrichment.functions.entries["my-function"].expires - Instant::now();
        assert!(
            left > Duration::from_secs(7195) && left <= Duration::from_secs(8640),
            "{left:?}"
        );
    }

    #[test]
    fn spreads_the_cache_ttl_of_functions_over_a_fifth_of_it() {
        let ttl = Duration::from_secs(600);

        let ttls: Vec<Duration> = (1..=1000)
            .map(|n| spread(ttl, &format!("fn-{n}")))
            .collect();

        let shortest = *ttls.iter().min().unwrap();
        let longest = *ttls.iter().max().unwrap();
        assert!(
            shortest >= ttl && shortest < Duration::from_secs(610),
            "{shortest:?}"
        );
        assert!(
            longest > Duration::from_secs(710) && longest < Duration::from_secs(720),
            "{longest:?}"
        );
        assert_eq!(spread(ttl, "fn-1"), ttls[0]);
    }

    #[tokio::test]
    async fn does_not_let_the_functions_of_an_invocation_expire_together() {
        let names: Vec<String> = (1..=100).map(|n| format!("fn-{n}")).collect();
        let found = FakeApi::default();
        for name in &names {
            found.function(name, fields(&[("Runtime", "provided.al2023")]));
        }
        let missing = FakeApi::default();
        let denied = FakeApi::default();
        denied.deny_function_lookups();

        for api in [found, missing, denied] {
            let mut enrichment = MetricsEnrichment::new(test_config());

            enrichment.prefetch_functions(&api, &names).await;

            assert_eq!(api.calls("get_function"), 100);
            let expiries = enrichment.functions.entries.values().map(|e| e.expires);
            let apart = expiries.clone().max().unwrap() - expiries.min().unwrap();
            assert!(apart > Duration::from_secs(100), "{apart:?}");
        }
    }

    #[tokio::test]
    async fn skips_lambda_lookup_without_function_name_dimension() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        let record = metric(json!({ "namespace": "AWS/Lambda", "dimensions": {} }));

        let properties = function_properties(&mut enrichment, &api, &record).await;

        assert_eq!(properties, None);
        assert_eq!(api.calls("get_function"), 0);
    }

    #[tokio::test]
    async fn skips_lambda_lookup_for_a_metric_of_another_namespace() {
        let api = FakeApi::default();
        api.function("my-function", fields(&[("Runtime", "provided.al2023")]));
        let mut enrichment = MetricsEnrichment::new(test_config());
        let record = metric(
            json!({ "namespace": "Custom/App", "dimensions": { "FunctionName": "my-function" } }),
        );

        let properties = function_properties(&mut enrichment, &api, &record).await;

        assert_eq!(properties, None);
        assert_eq!(api.calls("get_function"), 0);
    }

    #[tokio::test]
    async fn stops_function_lookups_when_invocation_budget_expires() {
        let api = FakeApi::default();
        api.tags(
            "arn:aws:lambda:us-east-1:123456789012:function:fn-1",
            &[("Team", "core")],
        );
        api.tags(
            "arn:aws:lambda:us-east-1:123456789012:function:fn-3",
            &[("Team", "core")],
        );
        api.function("fn-1", fields(&[("Runtime", "provided.al2023")]));
        api.function("fn-2", fields(&[("Runtime", "nodejs22.x")]));
        api.function("fn-3", fields(&[("Runtime", "python3.13")]));
        api.delay("get_function", Duration::from_millis(150));

        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.function_lookup_budget = Duration::from_millis(100);
        enrichment.functions.insert(
            "fn-2".to_string(),
            fields(&[("Runtime", "ruby3.3")]),
            Instant::now() - Duration::from_secs(1),
        );

        let lines = concat!(
            r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-1"}}"#,
            "\n",
            r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-2"}}"#,
            "\n",
            r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-3"}}"#,
            "\n"
        );
        let event = Event {
            records: vec![InputRecord {
                record_id: "1".to_string(),
                data: BASE64.encode(lines),
            }],
        };

        let response = enrichment.handle(&api, event).await;

        assert_eq!(response.records[0].result, "Ok");
        assert_eq!(api.calls("get_function"), 1);
        assert_eq!(
            String::from_utf8(BASE64.decode(&response.records[0].data).unwrap()).unwrap(),
            concat!(
                r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-1"},"tags":{"Team":"core"},"team":"core","properties":{"Runtime":"provided.al2023"}}"#,
                "\n",
                r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-2"},"properties":{"Runtime":"ruby3.3"}}"#,
                "\n",
                r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-3"},"tags":{"Team":"core"},"team":"core"}"#,
                "\n"
            )
        );
        assert_eq!(enrichment.functions.properties("fn-3"), None);

        api.delay("get_function", Duration::ZERO);
        let retry_event = Event {
            records: vec![InputRecord {
                record_id: "2".to_string(),
                data: BASE64.encode(
                    r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-3"}}"#,
                ),
            }],
        };
        let retry_response = enrichment.handle(&api, retry_event).await;
        assert_eq!(api.calls("get_function"), 2);
        assert_eq!(
            String::from_utf8(BASE64.decode(&retry_response.records[0].data).unwrap()).unwrap(),
            concat!(
                r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-3"},"tags":{"Team":"core"},"team":"core","properties":{"Runtime":"python3.13"}}"#,
                "\n"
            )
        );
    }

    #[tokio::test]
    async fn keeps_the_tags_that_expire_during_the_function_lookups() {
        let api = FakeApi::default();
        api.tags(
            "arn:aws:sqs:us-east-1:123456789012:jobs",
            &[("Team", "payments")],
        );
        api.function("fn-1", fields(&[("Runtime", "provided.al2023")]));
        api.delay("get_function", Duration::from_millis(100));
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.tags.insert(
            "arn:aws:sqs:us-east-1:123456789012:jobs".to_string(),
            fields(&[("Team", "payments")]),
            Instant::now() + Duration::from_millis(50),
        );
        let lines = concat!(
            r#"{"namespace":"AWS/SQS","metric_name":"NumberOfMessagesSent","dimensions":{"QueueName":"jobs"}}"#,
            "\n",
            r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-1"}}"#,
            "\n"
        );
        let event = Event {
            records: vec![InputRecord {
                record_id: "1".to_string(),
                data: BASE64.encode(lines),
            }],
        };

        let response = enrichment.handle(&api, event).await;

        assert_eq!(
            String::from_utf8(BASE64.decode(&response.records[0].data).unwrap()).unwrap(),
            concat!(
                r#"{"namespace":"AWS/SQS","metric_name":"NumberOfMessagesSent","dimensions":{"QueueName":"jobs"},"tags":{"Team":"payments"},"team":"payments"}"#,
                "\n",
                r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"fn-1"},"properties":{"Runtime":"provided.al2023"}}"#,
                "\n"
            )
        );
    }

    #[tokio::test]
    async fn enriches_lambda_metrics_with_tags_and_properties() {
        let api = FakeApi::default();
        api.tags(
            "arn:aws:lambda:us-east-1:123456789012:function:my-function",
            &[("Environment", "production")],
        );
        api.function(
            "my-function",
            fields(&[("Runtime", "provided.al2023"), ("Architecture", "arm64")]),
        );
        let mut enrichment = MetricsEnrichment::new(test_config());
        let lines = concat!(
            r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"my-function"},"value":{"sum":3.0}}"#,
            "\n",
            r#"{"namespace":"AWS/Lambda","metric_name":"Duration","dimensions":{"FunctionName":"my-function"},"value":{"avg":12.5}}"#,
            "\n"
        );
        let event = Event {
            records: vec![InputRecord {
                record_id: "1".to_string(),
                data: BASE64.encode(lines),
            }],
        };

        let response = enrichment.handle(&api, event).await;

        assert_eq!(response.records[0].result, "Ok");
        assert_eq!(api.calls("get_function"), 1);
        assert_eq!(
            String::from_utf8(BASE64.decode(&response.records[0].data).unwrap()).unwrap(),
            concat!(
                r#"{"namespace":"AWS/Lambda","metric_name":"Invocations","dimensions":{"FunctionName":"my-function"},"value":{"sum":3.0},"tags":{"Environment":"production"},"environment":"production","properties":{"Runtime":"provided.al2023","Architecture":"arm64"}}"#,
                "\n",
                r#"{"namespace":"AWS/Lambda","metric_name":"Duration","dimensions":{"FunctionName":"my-function"},"value":{"avg":12.5},"tags":{"Environment":"production"},"environment":"production","properties":{"Runtime":"provided.al2023","Architecture":"arm64"}}"#,
                "\n"
            )
        );
    }

    #[tokio::test]
    async fn returns_ec2_properties_for_the_ec2_namespace() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.instances = fresh(&[("i-test", fields(&[("InstanceType", "t3.nano")]))]);

        let properties = enrichment
            .properties_for_metric(
                &api,
                &metric(
                    json!({ "namespace": "AWS/EC2", "dimensions": { "InstanceId": "i-test" } }),
                ),
            )
            .await;

        assert_eq!(properties, Some(fields(&[("InstanceType", "t3.nano")])));
    }

    #[tokio::test]
    async fn returns_no_properties_for_an_unknown_namespace() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());

        let properties = enrichment
            .properties_for_metric(
                &api,
                &metric(json!({ "namespace": "AWS/Unknown", "dimensions": {} })),
            )
            .await;

        assert_eq!(properties, None);
    }

    #[tokio::test]
    async fn adds_both_tags_and_properties() {
        let api = FakeApi::default();
        let mut enrichment = MetricsEnrichment::new(test_config());
        enrichment.instances = fresh(&[(
            "i-enriched",
            fields(&[
                ("InstanceType", "t3.medium"),
                ("InstanceFamily", "t3"),
                ("InstanceSize", "medium"),
            ]),
        )]);
        enrichment.tags.insert(
            "arn:aws:ec2:us-east-1:123456789012:instance/i-enriched".to_string(),
            fields(&[("Name", "test-server"), ("Environment", "test")]),
            Instant::now() + Duration::from_secs(600),
        );
        let mut payload = metric(
            json!({ "namespace": "AWS/EC2", "metric_name": "CPUUtilization", "dimensions": { "InstanceId": "i-enriched" } }),
        );

        enrichment
            .enrich_record(
                &api,
                &mut payload,
                Some("arn:aws:ec2:us-east-1:123456789012:instance/i-enriched"),
            )
            .await;

        assert_eq!(
            Value::Object(payload).to_string(),
            r#"{"namespace":"AWS/EC2","metric_name":"CPUUtilization","dimensions":{"InstanceId":"i-enriched"},"tags":{"Name":"test-server","Environment":"test"},"resource_name":"test-server","environment":"test","properties":{"InstanceType":"t3.medium","InstanceFamily":"t3","InstanceSize":"medium"}}"#
        );
    }

    fn arn_of(value: Value) -> Option<String> {
        extract_resource_arn(&test_config(), &metric(value))
    }

    #[test]
    fn extracts_arns_from_dimensions() {
        assert_eq!(
            arn_of(json!({ "namespace": "AWS/EC2", "dimensions": { "InstanceId": "i-1234567890abcdef0" } })).as_deref(),
            Some("arn:aws:ec2:us-east-1:123456789012:instance/i-1234567890abcdef0")
        );
        assert_eq!(
            arn_of(json!({ "namespace": "AWS/EBS", "dimensions": { "VolumeId": "vol-1234567890abcdef0" } })).as_deref(),
            Some("arn:aws:ec2:us-east-1:123456789012:volume/vol-1234567890abcdef0")
        );
        assert_eq!(
            arn_of(json!({ "namespace": "AWS/RDS", "dimensions": { "DBInstanceIdentifier": "my-database" } }))
                .as_deref(),
            Some("arn:aws:rds:us-east-1:123456789012:db:my-database")
        );
        assert_eq!(
            arn_of(json!({ "namespace": "AWS/Lambda", "dimensions": { "FunctionName": "my-function" } })).as_deref(),
            Some("arn:aws:lambda:us-east-1:123456789012:function:my-function")
        );
        assert_eq!(
            arn_of(json!({ "namespace": "AWS/S3", "dimensions": { "BucketName": "my-bucket" } }))
                .as_deref(),
            Some("arn:aws:s3:::my-bucket")
        );
        assert_eq!(
            arn_of(
                json!({ "namespace": "AWS/NetworkELB", "dimensions": { "LoadBalancer": "net/my-lb/50dc6c495c0c9188" } })
            )
            .as_deref(),
            Some("arn:aws:elasticloadbalancing:us-east-1:123456789012:loadbalancer/net/my-lb/50dc6c495c0c9188")
        );
    }

    #[test]
    fn returns_none_for_missing_dimensions() {
        assert_eq!(
            arn_of(json!({ "namespace": "AWS/EC2", "dimensions": {} })),
            None
        );
    }

    #[tokio::test]
    async fn enriches_every_line_and_passes_undecodable_records_through() {
        let api = FakeApi::default();
        api.tags(
            "arn:aws:sqs:us-east-1:123456789012:jobs",
            &[("Team", "payments")],
        );
        let mut enrichment = MetricsEnrichment::new(test_config());
        let lines = concat!(
            r#"{"namespace":"AWS/SQS","metric_name":"NumberOfMessagesSent","dimensions":{"QueueName":"jobs"},"value":{"max":1.0}}"#,
            "\n",
            r#"{"namespace":"Custom","metric_name":"x","dimensions":{},"value":{"max":2}}"#,
            "\n"
        );
        let blank = InputRecord {
            record_id: "2".to_string(),
            data: BASE64.encode("\n \n"),
        };
        let event = Event {
            records: vec![
                InputRecord {
                    record_id: "1".to_string(),
                    data: BASE64.encode(lines),
                },
                blank.clone(),
            ],
        };

        let response = enrichment.handle(&api, event).await;

        assert_eq!(response.records[0].result, "Ok");
        assert_eq!(
            String::from_utf8(BASE64.decode(&response.records[0].data).unwrap()).unwrap(),
            concat!(
                r#"{"namespace":"AWS/SQS","metric_name":"NumberOfMessagesSent","dimensions":{"QueueName":"jobs"},"value":{"max":1.0},"tags":{"Team":"payments"},"team":"payments"}"#,
                "\n",
                r#"{"namespace":"Custom","metric_name":"x","dimensions":{},"value":{"max":2}}"#,
                "\n"
            )
        );
        assert_eq!(response.records[1], OutputRecord::unchanged(&blank));
    }
}
