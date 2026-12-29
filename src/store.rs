//! DynamoDB access. One table, three kinds of item:
//!
//! - images: `id` is a UUID. `status` and `sort` feed the `by-status` index.
//!   Pending images have the status `PENDING#<folder>` and sort by name.
//!   Sent images sort by the time they were sent.
//! - folders: `id` is `folder#<id>` and the status is `FOLDER`. `caption` is the default text.
//!   The general folder always exists; it has an item only once its text has been changed.
//! - daily locks: `id` is `run#YYYY-MM-DD#<folder>`. They have no `status`, so they stay out of the index.

use crate::sort_key;
use anyhow::{Context, Result, anyhow};
use aws_sdk_dynamodb::{
    Client,
    types::{AttributeValue as Av, ReturnValue, Select},
};
use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::HashMap;

const INDEX: &str = "by-status";
const PENDING: &str = "PENDING#";
const FOLDER: &str = "FOLDER";
const FOLDER_KEY: &str = "folder#";
/// The folder for images that aren't in any other. It can't be renamed or deleted.
pub const GENERAL: &str = "general";
const GENERAL_NAME: &str = "General";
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
    /// Id of the folder while pending, its name once sent.
    pub folder: String,
    pub sent_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub id: String,
    pub name: String,
    /// For the images of the folder that have no text of their own.
    pub text: String,
}

/// The text to post: the image's own, or its folder's, or the general one.
pub fn text_of<'a>(img: &'a Image, folder: &'a Folder, general: &'a Folder) -> &'a str {
    [&img.caption, &folder.text, &general.text].into_iter().find(|t| !t.is_empty()).map_or("", |t| t)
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

fn lock_key(day: &str, folder: &str) -> String {
    format!("run#{day}#{folder}")
}

fn pending_status(folder: &str) -> String {
    format!("{PENDING}{folder}")
}

fn parse(item: &Item) -> Result<Image> {
    let status = get(item, "status")?;
    Ok(Image {
        id: get(item, "id")?,
        name: get(item, "name")?,
        caption: get(item, "caption")?,
        s3_key: get(item, "s3_key")?,
        thumb_key: get(item, "thumb_key")?,
        content_type: get(item, "content_type")?,
        folder: match status.strip_prefix(PENDING) {
            Some(id) => id.into(),
            None => get(item, "folder")?,
        },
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
            .item("status", s(pending_status(&img.folder)))
            .item("sort", s(sort_key::pending(&img.name, &img.id)))
            .condition_expression("attribute_not_exists(id)")
            .send()
            .await
            .context("saving image")?;
        Ok(())
    }

    /// Pending images of one folder, in the order they will be sent.
    pub async fn queue(&self, folder: &str) -> Result<Vec<Image>> {
        self.list(&pending_status(folder)).await?.iter().map(parse).collect()
    }

    /// All folders by name, with the general one first.
    pub async fn folders(&self) -> Result<Vec<Folder>> {
        let mut general = Folder { id: GENERAL.into(), name: GENERAL_NAME.into(), text: String::new() };
        let mut out = vec![];
        for item in self.list(FOLDER).await? {
            let id = get(&item, "id")?;
            let id = id.strip_prefix(FOLDER_KEY).context("folder with a bad id")?.to_string();
            let text = get(&item, "caption")?;
            if id == GENERAL {
                general.text = text;
            } else {
                out.push(Folder { id, name: get(&item, "name")?, text });
            }
        }
        out.insert(0, general);
        Ok(out)
    }

    /// Creates a folder, or replaces its name and default text.
    pub async fn save_folder(&self, f: &Folder) -> Result<()> {
        self.db
            .put_item()
            .table_name(&self.table)
            .item("id", s(format!("{FOLDER_KEY}{}", f.id)))
            .item("name", s(&f.name))
            .item("caption", s(&f.text))
            .item("status", s(FOLDER))
            .item("sort", s(sort_key::pending(&f.name, &f.id)))
            .send()
            .await
            .context("saving folder")?;
        Ok(())
    }

    /// Deletes a folder. Its pending images go to the general one first, so none is left behind.
    pub async fn delete_folder(&self, id: &str) -> Result<()> {
        for img in self.queue(id).await? {
            self.edit(&img.id, &img.name, &img.caption, GENERAL).await?;
        }
        self.db
            .delete_item()
            .table_name(&self.table)
            .key("id", s(format!("{FOLDER_KEY}{id}")))
            .send()
            .await
            .context("deleting folder")?;
        Ok(())
    }

    async fn list(&self, status: &str) -> Result<Vec<Item>> {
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
                .expression_attribute_values(":s", s(status))
                .set_exclusive_start_key(start)
                .send()
                .await
                .with_context(|| format!("listing {status}"))?;
            out.extend(page.items().iter().cloned());
            start = page.last_evaluated_key;
            if start.is_none() {
                return Ok(out);
            }
        }
    }

    /// The last sent images, newest first.
    pub async fn history(&self, limit: i32) -> Result<Vec<Image>> {
        self.db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .key_condition_expression("#s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(SENT))
            .scan_index_forward(false)
            .limit(limit)
            .send()
            .await
            .context("listing history")?
            .items()
            .iter()
            .map(parse)
            .collect()
    }

    /// First pending image of a folder, by name. Index reads can be slightly stale, so each
    /// candidate is confirmed with a consistent read of the table.
    pub async fn next(&self, folder: &str) -> Result<Option<Image>> {
        let status = pending_status(folder);
        let page = self
            .db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .key_condition_expression("#s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(&status))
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
            if let Some(item) = fresh.item.filter(|i| get(i, "status").is_ok_and(|v| v == status)) {
                return parse(&item).map(Some);
            }
        }
        Ok(None)
    }

    pub async fn pending_count(&self, folder: &str) -> Result<i32> {
        let status = pending_status(folder);
        let r = self
            .db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .key_condition_expression("#s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(&status))
            .select(Select::Count)
            .send()
            .await
            .context("counting queue")?;
        Ok(r.count())
    }

    /// Updates a pending image, or moves it to another folder. Returns false if it is gone or already sent.
    pub async fn edit(&self, id: &str, name: &str, caption: &str, folder: &str) -> Result<bool> {
        let r = self
            .db
            .update_item()
            .table_name(&self.table)
            .key("id", s(id))
            .update_expression("SET #n = :n, caption = :c, #o = :o, #s = :f")
            .condition_expression("begins_with(#s, :p)")
            .expression_attribute_names("#n", "name")
            .expression_attribute_names("#o", "sort")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":n", s(name))
            .expression_attribute_values(":c", s(caption))
            .expression_attribute_values(":o", s(sort_key::pending(name, id)))
            .expression_attribute_values(":f", s(pending_status(folder)))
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
            .condition_expression("begins_with(#s, :p)")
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

    /// Moves an image to history, with the text it was sent with and the name its folder had.
    /// Returns false if it was deleted meanwhile.
    pub async fn mark_sent(&self, id: &str, text: &str, folder: &str, now: DateTime<Utc>) -> Result<bool> {
        let at = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        let r = self
            .db
            .update_item()
            .table_name(&self.table)
            .key("id", s(id))
            .update_expression("SET #s = :sent, sent_at = :at, #o = :at, caption = :c, folder = :f")
            .condition_expression("begins_with(#s, :p)")
            .expression_attribute_names("#s", "status")
            .expression_attribute_names("#o", "sort")
            .expression_attribute_values(":sent", s(SENT))
            .expression_attribute_values(":at", s(at))
            .expression_attribute_values(":c", s(text))
            .expression_attribute_values(":f", s(folder))
            .expression_attribute_values(":p", s(PENDING))
            .send()
            .await;
        match r {
            Ok(_) => Ok(true),
            Err(e) if e.as_service_error().is_some_and(|e| e.is_conditional_check_failed_exception()) => Ok(false),
            Err(e) => Err(e).context("marking image as sent"),
        }
    }

    /// Takes the lock of one folder for one day. The lease lets a retry take over from a run that crashed.
    pub async fn claim_day(&self, day: &str, folder: &str, now: DateTime<Utc>, lease_secs: i64) -> Result<Claim> {
        let key = lock_key(day, folder);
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

    pub async fn finish_day(&self, day: &str, folder: &str) -> Result<()> {
        self.db
            .update_item()
            .table_name(&self.table)
            .key("id", s(lock_key(day, folder)))
            .update_expression("SET done = :t")
            .expression_attribute_values(":t", Av::Bool(true))
            .send()
            .await
            .context("closing the daily lock")?;
        Ok(())
    }

    pub async fn release_day(&self, day: &str, folder: &str) -> Result<()> {
        self.db
            .delete_item()
            .table_name(&self.table)
            .key("id", s(lock_key(day, folder)))
            .send()
            .await
            .context("releasing the daily lock")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_text_then_folder_then_general() {
        let folder = |text: &str| Folder { id: "x".into(), name: "X".into(), text: text.into() };
        let img = |caption: &str| Image {
            id: "1".into(),
            name: "1.jpg".into(),
            caption: caption.into(),
            s3_key: String::new(),
            thumb_key: String::new(),
            content_type: "image/jpeg".into(),
            folder: "x".into(),
            sent_at: None,
        };
        assert_eq!(text_of(&img("own"), &folder("folder"), &folder("general")), "own");
        assert_eq!(text_of(&img(""), &folder("folder"), &folder("general")), "folder");
        assert_eq!(text_of(&img(""), &folder(""), &folder("general")), "general");
        assert_eq!(text_of(&img(""), &folder(""), &folder("")), "");
    }
}
