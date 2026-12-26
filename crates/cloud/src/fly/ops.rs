//! The control operations and the completion signal of each.

use std::collections::{HashMap, HashSet};

use reqwest::header::ACCEPT;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::ids;
use super::rest::{CREATE_TIMEOUT, FlyClient, MAX_JSON, MAX_PAGE, REQUEST_TIMEOUT};
use super::wire::{self, MAX_RAM_GB, Page, SpriteRecord, Usage, UsageRow};
use crate::token::Token;
use crate::{
    CheckpointId, CheckpointRef, CloudError, CreateSpec, EnvironmentId, EnvironmentInfo, Op,
    SpendLimit, UsageEntry, UsageQuery, UsageReport,
};

const MAX_COMMENT: usize = 512;
const PAGE_SIZE: &str = "500";
pub(super) const MAX_PAGES: usize = 10;
pub(super) const MAX_SPRITES: usize = 5_000;

impl FlyClient {
    /// Creates a sprite without starting it.
    pub(crate) async fn create(
        &self,
        token: &Token,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        let op = Op::Create;
        let body = json!({
            "name": spec.name.as_str(),
            "config": {"max_ram_gb": MAX_RAM_GB, "ephemeral_disk": false},
            "start": false,
        });
        let url = self.url(&["v1", "sprites"])?;
        let request = self.request(Method::POST, url, token)?.json(&body);
        let record: SpriteRecord = self
            .answer(
                op,
                request,
                &[StatusCode::OK, StatusCode::CREATED],
                CREATE_TIMEOUT,
                MAX_JSON,
            )
            .await?;
        if record.name.is_empty() {
            return Err(CloudError::OutcomeUnknown { op });
        }
        if record.name != spec.name.as_str() {
            return Err(CloudError::NotConfirmed { op });
        }
        Ok(record.info())
    }

    pub(crate) async fn fork(
        &self,
        token: &Token,
        from: &CheckpointRef,
        spec: &CreateSpec,
    ) -> Result<EnvironmentInfo, CloudError> {
        let op = Op::Fork;
        let source = ids::sprite_name(&from.environment)?;
        let body = json!({
            "id": ids::checkpoint_id(&from.checkpoint)?,
            "new_sprite_name": spec.name.as_str(),
            "ephemeral_disk": false,
        });
        let url = self.url(&["v1", "sprites", source, "fork"])?;
        let request = self.request(Method::POST, url, token)?.json(&body);
        let event = self.final_event(op, request).await?;
        if event.kind != "fork" {
            return Err(CloudError::NotConfirmed { op });
        }
        let record = event
            .sprite
            .and_then(SpriteRecord::parse)
            .ok_or(CloudError::OutcomeUnknown { op })?;
        if record.name != spec.name.as_str()
            || !absent_or(event.sprite_name.as_ref(), spec.name.as_str())
        {
            return Err(CloudError::NotConfirmed { op });
        }
        Ok(record.info())
    }

    pub(crate) async fn checkpoint(
        &self,
        token: &Token,
        env: &EnvironmentId,
        comment: Option<&str>,
    ) -> Result<CheckpointId, CloudError> {
        let op = Op::Checkpoint;
        let name = ids::sprite_name(env)?;
        if comment.is_some_and(|comment| comment.len() > MAX_COMMENT) {
            return Err(CloudError::InvalidInput {
                what: "checkpoint comment",
            });
        }
        let body = comment.map_or_else(|| json!({}), |comment| json!({ "comment": comment }));
        let url = self.url(&["v1", "sprites", name, "checkpoint"])?;
        let request = self.request(Method::POST, url, token)?.json(&body);
        let event = self.final_event(op, request).await?;
        event
            .data
            .as_ref()
            .filter(|_| event.kind == "info")
            .and_then(Value::as_str)
            .and_then(ids::checkpoint_of_info)
            .ok_or(CloudError::NotConfirmed { op })
    }

    /// Stops the sprite cold.
    pub(crate) async fn sleep(&self, token: &Token, env: &EnvironmentId) -> Result<(), CloudError> {
        let op = Op::Sleep;
        let name = ids::sprite_name(env)?;
        let url = self.url(&["v1", "sprites", name, "stop"])?;
        let request = self
            .request(Method::POST, url, token)?
            .json(&json!({"mode": "cold"}));
        let event = self.final_event(op, request).await?;
        let stopped = event.kind == "sprite_stopped"
            && event.status.as_ref().and_then(Value::as_str) == Some("stopped")
            && absent_or(event.name.as_ref(), name);
        stopped.then_some(()).ok_or(CloudError::NotConfirmed { op })
    }

    pub(crate) async fn wake(&self, token: &Token, env: &EnvironmentId) -> Result<(), CloudError> {
        let op = Op::Wake;
        let name = ids::sprite_name(env)?;
        let url = self.url(&["v1", "sprites", name, "start"])?;
        let request = self.request(Method::POST, url, token)?.json(&json!({}));
        let event = self.final_event(op, request).await?;
        let running = matches!(event.kind.as_str(), "sprite_resumed" | "vm")
            && event.status.as_ref().and_then(Value::as_str) == Some("running")
            && absent_or(event.name.as_ref(), name);
        running.then_some(()).ok_or(CloudError::NotConfirmed { op })
    }

    /// Asks Fly to delete the sprite. It never returns `Ok`: nothing documented says when
    /// the deletion is complete, and a later `GET` cannot prove it either.
    pub(crate) async fn destroy(
        &self,
        token: &Token,
        env: &EnvironmentId,
    ) -> Result<(), CloudError> {
        let op = Op::Destroy;
        let name = ids::sprite_name(env)?;
        let url = self.url(&["v1", "sprites", name])?;
        let request = self.request(Method::DELETE, url, token)?;
        // No status is accepted, so every success comes back as `NotConfirmed`.
        self.send(op, request, &[], Instant::now() + REQUEST_TIMEOUT)
            .await?;
        Err(CloudError::NotConfirmed { op })
    }

    /// The record of one sprite, for the operation `op`.
    pub(super) async fn get(
        &self,
        token: &Token,
        env: &EnvironmentId,
        op: Op,
    ) -> Result<SpriteRecord, CloudError> {
        let name = ids::sprite_name(env)?;
        let url = self.url(&["v1", "sprites", name])?;
        let request = self.request(Method::GET, url, token)?;
        let record: SpriteRecord = self
            .answer(op, request, &[StatusCode::OK], REQUEST_TIMEOUT, MAX_JSON)
            .await?;
        if record.name != name {
            return Err(CloudError::Provider { op, status: None });
        }
        Ok(record)
    }

    pub(crate) async fn list(&self, token: &Token) -> Result<Vec<EnvironmentInfo>, CloudError> {
        let records = self.records(token, Op::List).await?;
        Ok(records.iter().map(SpriteRecord::info).collect())
    }

    /// Every sprite of the organization, or an error: never a part of the list.
    async fn records(&self, token: &Token, op: Op) -> Result<Vec<SpriteRecord>, CloudError> {
        let malformed = || CloudError::Provider { op, status: None };
        let mut records = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut url = self.url(&["v1", "sprites"])?;
            url.query_pairs_mut()
                .append_pair("max_results", PAGE_SIZE)
                .extend_pairs(cursor.iter().map(|cursor| ("continuation_token", cursor)));
            let request = self
                .request(Method::GET, url, token)?
                .header(ACCEPT, "application/json");
            let page: Page = self
                .answer(op, request, &[StatusCode::OK], REQUEST_TIMEOUT, MAX_PAGE)
                .await?;
            let empty = page.sprites.is_empty();
            if page.sprites.len() > MAX_SPRITES - records.len() {
                return Err(malformed());
            }
            for value in page.sprites {
                records.push(SpriteRecord::parse(value).ok_or_else(malformed)?);
            }
            let next = page.next_continuation_token.filter(|next| !next.is_empty());
            match (page.has_more, next) {
                (false, None) => return Ok(records),
                (true, Some(next)) if !empty && seen.insert(next.clone()) => cursor = Some(next),
                _ => return Err(malformed()),
            }
        }
        Err(malformed())
    }

    pub(crate) async fn usage(
        &self,
        token: &Token,
        query: &UsageQuery,
    ) -> Result<UsageReport, CloudError> {
        // Judged before anything is sent, so that a bad start sends neither request.
        let start = ids::rfc3339_utc(query.start)?;
        let Some(env) = &query.environment else {
            return self.organization_usage(token, &start).await;
        };
        let name = ids::sprite_name(env)?;
        let usage = self
            .usage_rows(token, &["v1", "usage", name], &[("start", &start)])
            .await?;
        Ok(UsageReport {
            entries: vec![unpriced(env.clone())],
            partial: usage.partial,
        })
    }

    async fn organization_usage(
        &self,
        token: &Token,
        start: &str,
    ) -> Result<UsageReport, CloudError> {
        let op = Op::Usage;
        let query = [("start", start), ("group_by", "sprite")];
        let (usage, records) = tokio::join!(
            self.usage_rows(token, &["v1", "usage"], &query),
            self.records(token, op),
        );
        let (usage, records) = (usage?, records?);
        let names: HashMap<&str, &str> = records
            .iter()
            .filter_map(|record| Some((record.reference()?, record.name.as_str())))
            .collect();
        let mut report = UsageReport {
            entries: Vec::new(),
            partial: usage.partial,
        };
        let mut seen = HashSet::new();
        for row in usage.usage {
            let row: UsageRow =
                wire::object(row).ok_or(CloudError::Provider { op, status: None })?;
            match names.get(row.sprite_ref.as_str()) {
                Some(name) if seen.insert(row.sprite_ref) => {
                    report.entries.push(unpriced(EnvironmentId::new(*name)));
                }
                Some(_) => {}
                // A sprite that cannot be named is left out, and the report says so.
                None => report.partial = true,
            }
        }
        Ok(report)
    }

    async fn usage_rows(
        &self,
        token: &Token,
        path: &[&str],
        query: &[(&str, &str)],
    ) -> Result<Usage, CloudError> {
        let mut url = self.url(path)?;
        url.query_pairs_mut().extend_pairs(query);
        let request = self.request(Method::GET, url, token)?;
        self.answer(
            Op::Usage,
            request,
            &[StatusCode::OK],
            REQUEST_TIMEOUT,
            MAX_PAGE,
        )
        .await
    }

    /// The configured spend limit. Nothing here writes one.
    pub(crate) async fn spend_limit(
        &self,
        token: &Token,
        env: &EnvironmentId,
    ) -> Result<SpendLimit, CloudError> {
        let op = Op::SpendLimit;
        let record = self.get(token, env, op).await?;
        record
            .spend_limit()
            .ok_or(CloudError::Provider { op, status: None })
    }
}

/// An entry without amounts: Fly reports neither awake seconds nor a cost.
fn unpriced(environment: EnvironmentId) -> UsageEntry {
    UsageEntry {
        environment,
        awake_seconds: None,
        cost_usd_micros: None,
    }
}

/// An event may omit the sprite name (the path names the target), but not contradict it.
fn absent_or(name: Option<&Value>, expected: &str) -> bool {
    name.is_none_or(|name| name.as_str() == Some(expected))
}
