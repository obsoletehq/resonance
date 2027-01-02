use std::future::Future;

use serde_json::Value;

use crate::innertube::{
    RequestOptions, Result, post_as,
    profiles::{Profile, WEB_REMIX},
};

pub trait Transport: Sync {
    fn send(
        &self,
        profile: &'static Profile,
        endpoint: &str,
        body: Value,
        query: &str,
    ) -> impl Future<Output = Result<Value>> + Send;

    fn post(&self, endpoint: &str, body: Value) -> impl Future<Output = Result<Value>> + Send {
        self.send(&WEB_REMIX, endpoint, body, "")
    }
}

pub struct Live;

impl Transport for Live {
    async fn send(
        &self,
        profile: &'static Profile,
        endpoint: &str,
        body: Value,
        query: &str,
    ) -> Result<Value> {
        post_as(profile, endpoint, body, RequestOptions { query }).await
    }
}
