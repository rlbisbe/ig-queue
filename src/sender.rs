use crate::store::{Claim, Image, Store};
use anyhow::{Context, Result, bail};
use aws_sdk_sesv2::{
    primitives::Blob,
    types::{Attachment, Body, Content, Destination, EmailContent, Message},
};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;

/// Longer than the Lambda timeout (60 s), so a live run never loses its lock.
const LEASE_SECS: i64 = 90;

pub struct Sender {
    pub store: Store,
    pub s3: aws_sdk_s3::Client,
    pub ses: aws_sdk_sesv2::Client,
    pub bucket: String,
    pub from: String,
    pub to: String,
    pub tz: Tz,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Sent(String),
    QueueEmpty,
    AlreadyDone,
}

impl Sender {
    /// The scheduled run: at most one per local day.
    pub async fn run_daily(&self, now: DateTime<Utc>) -> Result<Outcome> {
        let day = now.with_timezone(&self.tz).format("%Y-%m-%d").to_string();
        match self.store.claim_day(&day, now, LEASE_SECS).await? {
            Claim::Acquired => {}
            Claim::AlreadyDone => return Ok(Outcome::AlreadyDone),
            // An error makes Lambda try again later, in case the other run crashed.
            Claim::InProgress => bail!("another run holds the lock for {day}"),
        }
        match self.send_next(now).await {
            Ok(outcome) => {
                self.store.finish_day(&day).await?;
                Ok(outcome)
            }
            Err(e) => {
                if let Err(release) = self.store.release_day(&day).await {
                    tracing::error!("{release:#}");
                }
                Err(e)
            }
        }
    }

    /// Sends the next image now, ignoring the daily lock.
    pub async fn send_next(&self, now: DateTime<Utc>) -> Result<Outcome> {
        let Some(img) = self.store.next().await? else {
            self.email(
                "Instagram: la cola está vacía",
                "No quedan imágenes por publicar. Sube más para continuar.",
                None,
            )
            .await?;
            return Ok(Outcome::QueueEmpty);
        };
        let left = (self.store.pending_count().await? - 1).max(0);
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
        let subject = format!("Instagram: {} ({verb} {left})", img.name);
        let body = if img.caption.is_empty() { "(sin texto)" } else { &img.caption };
        self.email(&subject, body, Some(attachment(&img, bytes.to_vec())?)).await?;

        if !self.store.mark_sent(&img.id, now).await? {
            tracing::warn!(id = img.id, "image was deleted while it was being sent");
        }
        Ok(Outcome::Sent(img.name))
    }

    async fn email(&self, subject: &str, body: &str, file: Option<Attachment>) -> Result<()> {
        let utf8 = |t: &str| Content::builder().data(t).charset("UTF-8").build();
        let message = Message::builder()
            .subject(utf8(subject)?)
            .body(Body::builder().text(utf8(body)?).build())
            .set_attachments(file.map(|f| vec![f]))
            .build();
        self.ses
            .send_email()
            .from_email_address(&self.from)
            .destination(Destination::builder().to_addresses(&self.to).build())
            .content(EmailContent::builder().simple(message).build())
            .send()
            .await
            .context("sending email")?;
        Ok(())
    }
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
    use super::file_name;

    #[test]
    fn attachment_names() {
        assert_eq!(file_name("001.JPG", "image/jpeg"), "001.JPG");
        assert_eq!(file_name("beach day", "image/png"), "beach day.png");
        assert_eq!(file_name("a/b:c.jpeg", "image/jpeg"), "a_b_c.jpeg");
    }
}
