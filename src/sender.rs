use crate::store::{Account, Claim, Folder, Image, MAIN, Store, general};
use anyhow::{Context, Result, bail};
use aws_sdk_sesv2::{
    primitives::Blob,
    types::{Attachment, Body, Content, Destination, EmailContent, Message},
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

/// Longer than the Lambda timeout (120 s), so a live run never loses its lock.
const LEASE_SECS: i64 = 150;

enum Done {
    /// What was sent.
    Yes(String),
    /// Another run did it today.
    Earlier,
    /// There was nothing to send.
    Nothing,
}

pub struct Sender {
    pub store: Store,
    pub s3: aws_sdk_s3::Client,
    pub ses: aws_sdk_sesv2::Client,
    pub bucket: String,
    /// Sender address. None sends from the address of each account to itself.
    pub from: Option<String>,
    /// The main account's address until it is edited.
    pub main_email: String,
    pub tz: Tz,
    /// Where the app is: every email ends with it.
    pub app_url: String,
}

impl Sender {
    /// The scheduled run: one email per folder, at most once per local day.
    /// Returns the names of the images it sent.
    pub async fn run_daily(&self, now: DateTime<Utc>) -> Result<Vec<String>> {
        let day = now.with_timezone(&self.tz).format("%Y-%m-%d").to_string();
        self.run(now, Some(&day)).await
    }

    /// Sends the next image of every folder now, ignoring the daily locks.
    pub async fn run_now(&self, now: DateTime<Utc>) -> Result<Vec<String>> {
        self.run(now, None).await
    }

    async fn run(&self, now: DateTime<Utc>, day: Option<&str>) -> Result<Vec<String>> {
        let (mut sent, mut failed) = (vec![], vec![]);
        // One account's or folder's problem doesn't stop the others.
        for account in self.store.accounts(&self.main_email).await? {
            if let Err(e) = self.run_account(&account, now, day, &mut sent, &mut failed).await {
                failed.push(format!("{}: {e:#}", account.name));
            }
        }
        // An error makes Lambda try again later. Folders already sent today are skipped then.
        if !failed.is_empty() {
            bail!("{} (sent: {sent:?})", failed.join("; "));
        }
        Ok(sent)
    }

    async fn run_account(
        &self,
        account: &Account,
        now: DateTime<Utc>,
        day: Option<&str>,
        sent: &mut Vec<String>,
        failed: &mut Vec<String>,
    ) -> Result<()> {
        let mut all_empty = true;
        for folder in self.store.folders(&account.id).await? {
            match self.once(day, &folder.id, now, self.send_next(account, &folder, now)).await {
                Ok(Done::Yes(name)) => {
                    all_empty = false;
                    sent.push(name);
                }
                Ok(Done::Earlier) => all_empty = false,
                Ok(Done::Nothing) => {}
                Err(e) => {
                    all_empty = false;
                    failed.push(format!("{}, {}: {e:#}", account.name, folder.name));
                }
            }
        }
        if all_empty {
            // Its lock belongs to no folder.
            let lock = if account.id == MAIN { "empty".into() } else { format!("empty#{}", account.id) };
            self.once(day, &lock, now, async {
                self.email(
                    &account.email,
                    "Instagram: la cola está vacía",
                    "No quedan imágenes por publicar. Sube más para continuar.",
                    None,
                )
                .await?;
                Ok(Some(String::new()))
            })
            .await?;
        }
        Ok(())
    }

    /// Does the work under its lock for the day, if there is a day.
    /// Work that finds nothing to send leaves the lock free.
    async fn once(
        &self,
        day: Option<&str>,
        lock: &str,
        now: DateTime<Utc>,
        work: impl Future<Output = Result<Option<String>>>,
    ) -> Result<Done> {
        let done = |r: Option<String>| r.map_or(Done::Nothing, Done::Yes);
        let Some(day) = day else { return work.await.map(done) };
        match self.store.claim_day(day, lock, now, LEASE_SECS).await? {
            Claim::Acquired => {}
            Claim::AlreadyDone => return Ok(Done::Earlier),
            Claim::InProgress => bail!("another run holds the lock for {day}"),
        }
        let result = work.await;
        if let Ok(Some(_)) = result {
            self.store.finish_day(day, lock).await?;
        } else if let Err(release) = self.store.release_day(day, lock).await {
            tracing::error!("{release:#}");
        }
        result.map(done)
    }

    /// Emails the next image of a folder and returns its name. None if the folder is empty.
    async fn send_next(&self, account: &Account, folder: &Folder, now: DateTime<Utc>) -> Result<Option<String>> {
        let Some(img) = self.store.next(&folder.id).await? else { return Ok(None) };
        let left = (self.store.pending_count(&folder.id).await? - 1).max(0);
        let bytes = self
            .s3
            .get_object()
            .bucket(&self.bucket)
            .key(&img.s3_key)
            .send()
            .await
            .with_context(|| format!("fetching {}", img.name))?
            .body
            .collect()
            .await
            .context("downloading image")?
            .into_bytes();

        let verb = if left == 1 { "queda" } else { "quedan" };
        let place = if folder.id == general(&account.id) { String::new() } else { format!(" · {}", folder.name) };
        let subject = format!("Instagram{place}: {} ({verb} {left})", img.name);
        let body = if img.caption.is_empty() { "(sin texto)" } else { &img.caption };
        self.email(&account.email, &subject, body, Some(attachment(&img, bytes.to_vec())?)).await?;

        if !self.store.mark_sent(&account.id, &img.id, &folder.name, now).await? {
            tracing::warn!(id = img.id, "image was deleted while it was being sent");
        }
        Ok(Some(img.name))
    }

    async fn email(&self, to: &str, subject: &str, body: &str, file: Option<Attachment>) -> Result<()> {
        let body = with_link(body, &self.app_url);
        let utf8 = |t: &str| Content::builder().data(t).charset("UTF-8").build();
        let message = Message::builder()
            .subject(utf8(subject)?)
            .body(Body::builder().text(utf8(&body)?).build())
            .set_attachments(file.map(|f| vec![f]))
            .build();
        self.ses
            .send_email()
            .from_email_address(self.from.as_deref().unwrap_or(to))
            .destination(Destination::builder().to_addresses(to).build())
            .content(EmailContent::builder().simple(message).build())
            .send()
            .await
            .context("sending email")?;
        Ok(())
    }
}

/// The line keeps the link apart from the text that is copied into Instagram.
fn with_link(body: &str, url: &str) -> String {
    format!("{}\n\n──────────\nAbrir la aplicación: {url}\n", body.trim_end())
}

fn attachment(img: &Image, bytes: Vec<u8>) -> Result<Attachment> {
    Ok(Attachment::builder()
        .file_name(file_name(&img.name, &img.content_type))
        .content_type(&img.content_type)
        .raw_content(Blob::new(bytes))
        .build()?)
}

/// Makes sure the attachment has an extension, so phones open it as a picture.
fn file_name(name: &str, content_type: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || "/\\\"<>:|?*;".contains(c) { '_' } else { c })
        .collect();
    let (ext, known): (&str, &[&str]) = match content_type {
        "image/png" => ("png", &[".png"]),
        "image/webp" => ("webp", &[".webp"]),
        _ => ("jpg", &[".jpg", ".jpeg"]),
    };
    let lower = clean.to_lowercase();
    if known.iter().any(|k| lower.ends_with(k)) { clean } else { format!("{clean}.{ext}") }
}

#[cfg(test)]
mod tests {
    use super::{file_name, with_link};

    #[test]
    fn the_link_comes_last() {
        let body = with_link("Gorro de punto\n\n#punto\n", "https://app.example.com");
        assert_eq!(body, "Gorro de punto\n\n#punto\n\n──────────\nAbrir la aplicación: https://app.example.com\n");
    }

    #[test]
    fn attachment_names() {
        assert_eq!(file_name("001.JPG", "image/jpeg"), "001.JPG");
        assert_eq!(file_name("beach day", "image/png"), "beach day.png");
        assert_eq!(file_name("a/b:c.jpeg", "image/jpeg"), "a_b_c.jpeg");
    }
}
