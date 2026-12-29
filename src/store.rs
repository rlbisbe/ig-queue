//! DynamoDB access. One table, two kinds of item:
//!
//! - images: `id` is a UUID. `status` and `sort` feed the `by-status` index.
//!   Pending images sort by name, sent images by the time they were sent.
//! - daily locks: `id` is `run#YYYY-MM-DD`. They have no `status`, so they stay out of the index.

use crate::sort_key;
use anyhow::{Context, Result, anyhow};
use aws_sdk_dynamodb::{
    Client,
    types::{AttributeValue as Av, ReturnValue, Select},
};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::HashMap;

const INDEX: &str = "by-status";
const PENDING: &str = "PENDING";
const SENT: &str = "SENT";

type Item = HashMap<String, Av>;

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub id: String,
    pub name: String,
    pub caption: String,
    pub s3_key: String,
    pub thumb_key: String,
    pub content_type: String,
    pub sent_at: Option<String>,
}

#[derive(Clone)]
pub struct Store {
    db: Client,
    table: String,
}

#[derive(Debug, PartialEq)]
pub enum Claim {
    Acquired,
    AlreadyDone,
    InProgress,
}

fn s(v: impl Into<String>) -> Av {
    Av::S(v.into())
}

fn get(item: &Item, key: &str) -> Result<String> {
    item.get(key)
        .and_then(|v| v.as_s().ok())
        .cloned()
        .ok_or_else(|| anyhow!("item has no {key}"))
}

fn is_pending(item: &Item) -> bool {
    get(item, "status").is_ok_and(|v| v == PENDING)
}

fn parse(item: &Item) -> Result<Image> {
    Ok(Image {
        id: get(item, "id")?,
        name: get(item, "name")?,
        caption: get(item, "caption")?,
        s3_key: get(item, "s3_key")?,
        thumb_key: get(item, "thumb_key")?,
        content_type: get(item, "content_type")?,
        sent_at: get(item, "sent_at").ok(),
    })
}

impl Store {
    pub fn new(db: Client, table: String) -> Self {
        Self { db, table }
    }

    pub async fn add(&self, img: &Image, now: DateTime<Utc>) -> Result<()> {
        self.db
            .put_item()
            .table_name(&self.table)
            .item("id", s(&img.id))
            .item("name", s(&img.name))
            .item("caption", s(&img.caption))
            .item("s3_key", s(&img.s3_key))
            .item("thumb_key", s(&img.thumb_key))
            .item("content_type", s(&img.content_type))
            .item("created_at", s(now.to_rfc3339_opts(SecondsFormat::Millis, true)))
            .item("status", s(PENDING))
            .item("sort", s(sort_key::pending(&img.name, &img.id)))
            .condition_expression("attribute_not_exists(id)")
            .send()
            .await
            .context("saving image")?;
        Ok(())
    }

    /// All pending images, in the order they will be sent.
    pub async fn queue(&self) -> Result<Vec<Image>> {
        let mut out = vec![];
        let mut start: Option<Item> = None;
        loop {
            let page = self
                .db
                .query()
                .table_name(&self.table)
                .index_name(INDEX)
                .key_condition_expression("#s = :s")
                .expression_attribute_names("#s", "status")
                .expression_attribute_values(":s", s(PENDING))
                .set_exclusive_start_key(start)
                .send()
                .await
                .context("listing queue")?;
            for item in page.items() {
                out.push(parse(item)?);
            }
            start = page.last_evaluated_key;
            if start.is_none() {
                return Ok(out);
            }
        }
    }

    /// Sent images, newest first, older than `before` (a `sent_at` value) if given.
    pub async fn history(&self, before: Option<&str>, limit: i32) -> Result<Vec<Image>> {
        let mut q = self
            .db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(SENT))
            .scan_index_forward(false)
            .limit(limit);
        q = match before {
            Some(b) => q
                .key_condition_expression("#s = :s AND #o < :b")
                .expression_attribute_names("#o", "sort")
                .expression_attribute_values(":b", s(b)),
            None => q.key_condition_expression("#s = :s"),
        };
        q.send().await.context("listing history")?.items().iter().map(parse).collect()
    }

    /// First pending image by name. Index reads can be slightly stale, so each
    /// candidate is confirmed with a consistent read of the table.
    pub async fn next(&self) -> Result<Option<Image>> {
        let page = self
            .db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .key_condition_expression("#s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(PENDING))
            .limit(10)
            .send()
            .await
            .context("finding next image")?;
        for candidate in page.items() {
            let fresh = self
                .db
                .get_item()
                .table_name(&self.table)
                .key("id", s(get(candidate, "id")?))
                .consistent_read(true)
                .send()
                .await
                .context("reading next image")?;
            if let Some(item) = fresh.item.filter(is_pending) {
                return parse(&item).map(Some);
            }
        }
        Ok(None)
    }

    pub async fn pending_count(&self) -> Result<i32> {
        let r = self
            .db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .key_condition_expression("#s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(PENDING))
            .select(Select::Count)
            .send()
            .await
            .context("counting queue")?;
        Ok(r.count())
    }

    /// Updates a pending image. Returns false if it is gone or already sent.
    pub async fn edit(&self, id: &str, name: &str, caption: &str) -> Result<bool> {
        let r = self
            .db
            .update_item()
            .table_name(&self.table)
            .key("id", s(id))
            .update_expression("SET #n = :n, caption = :c, #o = :o")
            .condition_expression("#s = :p")
            .expression_attribute_names("#n", "name")
            .expression_attribute_names("#o", "sort")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":n", s(name))
            .expression_attribute_values(":c", s(caption))
            .expression_attribute_values(":o", s(sort_key::pending(name, id)))
            .expression_attribute_values(":p", s(PENDING))
            .send()
            .await;
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.as_service_error().is_some_and(|e| e.is_conditional_check_failed_exception()) => Ok(false),
            Err(e) => Err(e).context("editing image"),
        }
    }

    /// Deletes a pending image and returns it. None if it is gone or already sent.
    pub async fn delete(&self, id: &str) -> Result<Option<Image>> {
        let r = self
            .db
            .delete_item()
            .table_name(&self.table)
            .key("id", s(id))
            .condition_expression("#s = :p")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":p", s(PENDING))
            .return_values(ReturnValue::AllOld)
            .send()
            .await;
        match r {
            Ok(o) => o.attributes().map(parse).transpose(),
            Err(e) if e.as_service_error().is_some_and(|e| e.is_conditional_check_failed_exception()) => Ok(None),
            Err(e) => Err(e).context("deleting image"),
        }
    }

    /// Moves an image to history. Returns false if it was deleted meanwhile.
    pub async fn mark_sent(&self, id: &str, now: DateTime<Utc>) -> Result<bool> {
        let at = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        let r = self
            .db
            .update_item()
            .table_name(&self.table)
            .key("id", s(id))
            .update_expression("SET #s = :sent, sent_at = :at, #o = :at")
            .condition_expression("#s = :p")
            .expression_attribute_names("#s", "status")
            .expression_attribute_names("#o", "sort")
            .expression_attribute_values(":sent", s(SENT))
            .expression_attribute_values(":at", s(at))
            .expression_attribute_values(":p", s(PENDING))
            .send()
            .await;
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.as_service_error().is_some_and(|e| e.is_conditional_check_failed_exception()) => Ok(false),
            Err(e) => Err(e).context("marking image as sent"),
        }
    }

    /// Takes the lock for one day. The lease lets a retry take over from a run that crashed.
    pub async fn claim_day(&self, day: &str, now: DateTime<Utc>, lease_secs: i64) -> Result<Claim> {
        let key = format!("run#{day}");
        let r = self
            .db
            .put_item()
            .table_name(&self.table)
            .item("id", s(&key))
            .item("lease_until", Av::N((now.timestamp() + lease_secs).to_string()))
            .condition_expression("attribute_not_exists(id) OR (attribute_not_exists(done) AND lease_until < :now)")
            .expression_attribute_values(":now", Av::N(now.timestamp().to_string()))
            .send()
            .await;
        match r {
            Ok(_) => return Ok(Claim::Acquired),
            Err(e) if e.as_service_error().is_some_and(|e| e.is_conditional_check_failed_exception()) => {}
            Err(e) => return Err(e).context("taking the daily lock"),
        }
        let lock = self
            .db
            .get_item()
            .table_name(&self.table)
            .key("id", s(key))
            .consistent_read(true)
            .send()
            .await
            .context("reading the daily lock")?;
        let done = lock.item.is_some_and(|i| i.contains_key("done"));
        Ok(if done { Claim::AlreadyDone } else { Claim::InProgress })
    }

    pub async fn finish_day(&self, day: &str) -> Result<()> {
        self.db
            .update_item()
            .table_name(&self.table)
            .key("id", s(format!("run#{day}")))
            .update_expression("SET done = :t")
            .expression_attribute_values(":t", Av::Bool(true))
            .send()
            .await
            .context("closing the daily lock")?;
        Ok(())
    }

    pub async fn release_day(&self, day: &str) -> Result<()> {
        self.db
            .delete_item()
            .table_name(&self.table)
            .key("id", s(format!("run#{day}")))
            .send()
            .await
            .context("releasing the daily lock")?;
        Ok(())
    }
}
