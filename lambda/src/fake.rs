//! An in-memory stand-in for the AWS APIs the Lambdas call, for the tests.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use tokio::time::sleep;

use crate::metrics::{FunctionPage, MetricsApi};
use crate::tags::TagApi;
use crate::{Error, Fields};

pub fn fields(pairs: &[(&str, &str)]) -> Fields {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Value::from(*v)))
        .collect()
}

/// Every API answers empty until a test sets a response; `fail` makes one return an error, and
/// `delay` makes each call of `list_functions` or `get_function` take that long on the clock of
/// tokio.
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
    /// The pages of the function listing. The marker of a page is its index.
    function_pages: Vec<Vec<(String, Fields)>>,
    /// The index of each page `list_functions` was asked for, in the order of the calls.
    pages_asked: Vec<usize>,
    function: HashMap<String, Fields>,
    failing: HashSet<&'static str>,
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

    pub fn function_pages(&self, pages: Vec<Vec<(String, Fields)>>) {
        self.state.lock().unwrap().function_pages = pages;
    }

    pub fn pages_asked(&self) -> Vec<usize> {
        self.state.lock().unwrap().pages_asked.clone()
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

    async fn wait(&self, api: &'static str) {
        let delay = self.state.lock().unwrap().delays.get(api).copied();
        if let Some(delay) = delay {
            sleep(delay).await;
        }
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

    async fn list_functions(&self, marker: Option<&str>) -> Result<FunctionPage, Error> {
        self.wait("list_functions").await;
        let index = marker.map_or(0, |marker| marker.parse().unwrap());
        self.state.lock().unwrap().pages_asked.push(index);
        let state = self.call("list_functions")?;
        let page = state.function_pages.get(index).cloned().unwrap_or_default();
        let next = (index + 1 < state.function_pages.len()).then(|| (index + 1).to_string());
        Ok((page, next))
    }

    async fn get_function(&self, name: &str) -> Result<Fields, Error> {
        self.wait("get_function").await;
        let state = self.call("get_function")?;
        state
            .function
            .get(name)
            .cloned()
            .ok_or_else(|| format!("ResourceNotFoundException: {name}").into())
    }
}
