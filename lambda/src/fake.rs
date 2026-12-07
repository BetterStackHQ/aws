//! An in-memory stand-in for the AWS APIs the Lambdas call, for the tests.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::metrics::{LookupError, MetricsApi};
use crate::tags::TagApi;
use crate::{Error, Fields};

pub fn fields(pairs: &[(&str, &str)]) -> Fields {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Value::from(*v)))
        .collect()
}

/// Every API answers empty until a test sets a response. `fail` makes one return an error that can
/// pass, `fail_function` does that for one function, and `deny_function_lookups` makes
/// `get_function` return an error that stays, as `deny_function` does for one function.
#[derive(Default)]
pub struct FakeApi {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    tags: Vec<(String, Fields)>,
    /// Keyed by the id asked for, None for the bulk listing.
    instances: HashMap<Option<String>, Vec<(String, Fields)>>,
    volumes: HashMap<Option<String>, Vec<(String, Fields)>>,
    db_instances: HashMap<Option<String>, Vec<(String, Fields)>>,
    function: HashMap<String, Fields>,
    failing: HashSet<&'static str>,
    failing_functions: HashSet<String>,
    denied_functions: HashSet<String>,
    function_lookups_denied: bool,
    delays: HashMap<&'static str, Duration>,
    calls: HashMap<&'static str, usize>,
}

impl FakeApi {
    pub fn tags(&self, arn: &str, tags: &[(&str, &str)]) {
        self.state
            .lock()
            .unwrap()
            .tags
            .push((arn.to_string(), fields(tags)));
    }

    pub fn instances(&self, id: Option<&str>, instances: Vec<(String, Fields)>) {
        self.state
            .lock()
            .unwrap()
            .instances
            .insert(id.map(String::from), instances);
    }

    pub fn volumes(&self, id: Option<&str>, volumes: Vec<(String, Fields)>) {
        self.state
            .lock()
            .unwrap()
            .volumes
            .insert(id.map(String::from), volumes);
    }

    pub fn function(&self, name: &str, properties: Fields) {
        self.state
            .lock()
            .unwrap()
            .function
            .insert(name.to_string(), properties);
    }

    pub fn fail(&self, api: &'static str) {
        self.state.lock().unwrap().failing.insert(api);
    }

    pub fn fail_function(&self, name: &str) {
        self.state
            .lock()
            .unwrap()
            .failing_functions
            .insert(name.to_string());
    }

    pub fn deny_function(&self, name: &str) {
        self.state
            .lock()
            .unwrap()
            .denied_functions
            .insert(name.to_string());
    }

    pub fn deny_function_lookups(&self) {
        self.state.lock().unwrap().function_lookups_denied = true;
    }

    pub fn recover(&self, api: &'static str) {
        self.state.lock().unwrap().failing.remove(api);
    }

    pub fn delay(&self, api: &'static str, delay: Duration) {
        self.state.lock().unwrap().delays.insert(api, delay);
    }

    pub fn calls(&self, api: &'static str) -> usize {
        self.state
            .lock()
            .unwrap()
            .calls
            .get(api)
            .copied()
            .unwrap_or(0)
    }

    fn call(&self, api: &'static str) -> Result<std::sync::MutexGuard<'_, State>, Error> {
        let mut state = self.state.lock().unwrap();
        *state.calls.entry(api).or_default() += 1;
        if state.failing.contains(api) {
            return Err(format!("{api} failed").into());
        }
        Ok(state)
    }
}

impl TagApi for FakeApi {
    async fn get_resources(&self, arns: &[String]) -> Result<Vec<(String, Fields)>, Error> {
        let state = self.call("get_resources")?;
        Ok(state
            .tags
            .iter()
            .filter(|(arn, _)| arns.contains(arn))
            .cloned()
            .collect())
    }
}

impl MetricsApi for FakeApi {
    async fn describe_instances(&self, id: Option<&str>) -> Result<Vec<(String, Fields)>, Error> {
        let state = self.call("describe_instances")?;
        Ok(state
            .instances
            .get(&id.map(String::from))
            .cloned()
            .unwrap_or_default())
    }

    async fn describe_volumes(&self, id: Option<&str>) -> Result<Vec<(String, Fields)>, Error> {
        let state = self.call("describe_volumes")?;
        Ok(state
            .volumes
            .get(&id.map(String::from))
            .cloned()
            .unwrap_or_default())
    }

    async fn describe_db_instances(
        &self,
        id: Option<&str>,
    ) -> Result<Vec<(String, Fields)>, Error> {
        let state = self.call("describe_db_instances")?;
        Ok(state
            .db_instances
            .get(&id.map(String::from))
            .cloned()
            .unwrap_or_default())
    }

    async fn get_function(&self, name: &str) -> Result<Option<Fields>, LookupError> {
        let (delay, result) = {
            let state = self.call("get_function").map_err(|error| LookupError {
                error,
                transient: true,
            })?;
            if state.function_lookups_denied || state.denied_functions.contains(name) {
                return Err(LookupError {
                    error: "AccessDeniedException".into(),
                    transient: false,
                });
            }
            if state.failing_functions.contains(name) {
                return Err(LookupError {
                    error: format!("get_function failed for {name}").into(),
                    transient: true,
                });
            }
            (
                state.delays.get("get_function").copied(),
                state.function.get(name).cloned(),
            )
        };
        if let Some(delay) = delay {
            std::thread::sleep(delay);
        }
        Ok(result)
    }
}
