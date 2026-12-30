//! DynamoDB access. One table, four kinds of item:
//!
//! - images: `id` is a UUID. `status` and `sort` feed the `by-status` index.
//!   Pending images have the status `PENDING#<folder>` and sort by name.
//!   Sent images have the status `SENT` and sort by the time they were sent.
//! - folders: `id` is `folder#<id>` and the status is `FOLDER`. The general one always exists and has no item.
//! - accounts: `id` is `account#<id>` and the status is `ACCOUNT`. The main one always exists; it has an item
//!   once it has been edited. `SENT` and `FOLDER` are the main account's: the others add `#<account>`.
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
const GENERAL: &str = "general";
const GENERAL_NAME: &str = "General";
const SENT: &str = "SENT";
const ACCOUNT: &str = "ACCOUNT";
const ACCOUNT_KEY: &str = "account#";
/// The first account. It can be edited but not deleted.
pub const MAIN: &str = "main";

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
}

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub email: String,
}

/// The folder of an account for images that aren't in any other. It can't be renamed or deleted.
pub fn general(account: &str) -> String {
    of_account(GENERAL, account)
}

fn of_account(what: &str, account: &str) -> String {
    if account == MAIN {
        what.into()
    } else {
        format!("{what}#{account}")
    }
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
            .item(
                "created_at",
                s(now.to_rfc3339_opts(SecondsFormat::Millis, true)),
            )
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
        self.list(&pending_status(folder))
            .await?
            .iter()
            .map(parse)
            .collect()
    }

    /// All accounts by name, with the main one first. `email` is the main one's until it's edited.
    pub async fn accounts(&self, email: &str) -> Result<Vec<Account>> {
        let name = email.split('@').next().unwrap_or(email);
        let mut out = vec![Account {
            id: MAIN.into(),
            name: name.into(),
            email: email.into(),
        }];
        for item in self.list(ACCOUNT).await? {
            let id = get(&item, "id")?;
            let id = id
                .strip_prefix(ACCOUNT_KEY)
                .context("account with a bad id")?
                .to_string();
            let account = Account {
                id,
                name: get(&item, "name")?,
                email: get(&item, "email")?,
            };
            if account.id == MAIN {
                out[0] = account
            } else {
                out.push(account)
            }
        }
        Ok(out)
    }

    /// Creates an account, or replaces its name and address.
    pub async fn save_account(&self, a: &Account) -> Result<()> {
        self.db
            .put_item()
            .table_name(&self.table)
            .item("id", s(format!("{ACCOUNT_KEY}{}", a.id)))
            .item("name", s(&a.name))
            .item("email", s(&a.email))
            .item("status", s(ACCOUNT))
            .item("sort", s(sort_key::pending(&a.name, &a.id)))
            .send()
            .await
            .context("saving account")?;
        Ok(())
    }

    /// Deletes an account and its folders. Its history stays in the table.
    pub async fn delete_account(&self, id: &str) -> Result<()> {
        for folder in self.folders(id).await? {
            self.delete_item(format!("{FOLDER_KEY}{}", folder.id))
                .await
                .context("deleting folder")?;
        }
        self.delete_item(format!("{ACCOUNT_KEY}{id}"))
            .await
            .context("deleting account")
    }

    async fn delete_item(&self, key: String) -> Result<()> {
        self.db
            .delete_item()
            .table_name(&self.table)
            .key("id", s(key))
            .send()
            .await?;
        Ok(())
    }

    /// All folders of an account by name, with the general one first.
    pub async fn folders(&self, account: &str) -> Result<Vec<Folder>> {
        let mut out = vec![Folder {
            id: general(account),
            name: GENERAL_NAME.into(),
        }];
        for item in self.list(&of_account(FOLDER, account)).await? {
            let id = get(&item, "id")?;
            let id = id
                .strip_prefix(FOLDER_KEY)
                .context("folder with a bad id")?
                .to_string();
            out.push(Folder {
                id,
                name: get(&item, "name")?,
            });
        }
        Ok(out)
    }

    /// Creates a folder, or renames it.
    pub async fn save_folder(&self, account: &str, f: &Folder) -> Result<()> {
        self.db
            .put_item()
            .table_name(&self.table)
            .item("id", s(format!("{FOLDER_KEY}{}", f.id)))
            .item("name", s(&f.name))
            .item("status", s(of_account(FOLDER, account)))
            .item("sort", s(sort_key::pending(&f.name, &f.id)))
            .send()
            .await
            .context("saving folder")?;
        Ok(())
    }

    /// Deletes a folder. Its pending images go to the general one first, so none is left behind.
    pub async fn delete_folder(&self, account: &str, id: &str) -> Result<()> {
        for img in self.queue(id).await? {
            self.edit(&img.id, &img.name, &img.caption, &general(account))
                .await?;
        }
        self.delete_item(format!("{FOLDER_KEY}{id}"))
            .await
            .context("deleting folder")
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

    /// The last images an account sent, newest first.
    pub async fn history(&self, account: &str, limit: i32) -> Result<Vec<Image>> {
        self.db
            .query()
            .table_name(&self.table)
            .index_name(INDEX)
            .key_condition_expression("#s = :s")
            .expression_attribute_names("#s", "status")
            .expression_attribute_values(":s", s(of_account(SENT, account)))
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
            if let Some(item) = fresh
                .item
                .filter(|i| get(i, "status").is_ok_and(|v| v == status))
            {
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
            Err(e)
                if e.as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(false)
            }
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
            Err(e)
                if e.as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(None)
            }
            Err(e) => Err(e).context("deleting image"),
        }
    }

    /// Moves an image to the history of its account, with the name its folder had.
    /// Returns false if it was deleted meanwhile.
    pub async fn mark_sent(
        &self,
        account: &str,
        id: &str,
        folder: &str,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let at = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        let r = self
            .db
            .update_item()
            .table_name(&self.table)
            .key("id", s(id))
            .update_expression("SET #s = :sent, sent_at = :at, #o = :at, folder = :f")
            .condition_expression("begins_with(#s, :p)")
            .expression_attribute_names("#s", "status")
            .expression_attribute_names("#o", "sort")
            .expression_attribute_values(":sent", s(of_account(SENT, account)))
            .expression_attribute_values(":at", s(at))
            .expression_attribute_values(":f", s(folder))
            .expression_attribute_values(":p", s(PENDING))
            .send()
            .await;
        match r {
            Ok(_) => Ok(true),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) =>
            {
                Ok(false)
            }
            Err(e) => Err(e).context("marking image as sent"),
        }
    }

    /// Takes the lock of one folder for one day. The lease lets a retry take over from a run that crashed.
    pub async fn claim_day(
        &self,
        day: &str,
        folder: &str,
        now: DateTime<Utc>,
        lease_secs: i64,
    ) -> Result<Claim> {
        let key = lock_key(day, folder);
        let r = self
            .db
            .put_item()
            .table_name(&self.table)
            .item("id", s(&key))
            .item(
                "lease_until",
                Av::N((now.timestamp() + lease_secs).to_string()),
            )
            .condition_expression(
                "attribute_not_exists(id) OR (attribute_not_exists(done) AND lease_until < :now)",
            )
            .expression_attribute_values(":now", Av::N(now.timestamp().to_string()))
            .send()
            .await;
        match r {
            Ok(_) => return Ok(Claim::Acquired),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|e| e.is_conditional_check_failed_exception()) => {}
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
        Ok(if done {
            Claim::AlreadyDone
        } else {
            Claim::InProgress
        })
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
        self.delete_item(lock_key(day, folder))
            .await
            .context("releasing the daily lock")
    }
}
