use anyhow::Result;
use aws_config::BehaviorVersion;
use chrono::Utc;
use ig_queue::{config, sender::Sender, store::Store};
use lambda_runtime::{Error, LambdaEvent, service_fn};
use serde_json::{Value, json};

#[tokio::main]
async fn main() -> Result<(), Error> {
    config::init_tracing();
    let aws = aws_config::load_defaults(BehaviorVersion::latest()).await;
    let sender = Sender {
        store: Store::new(aws_sdk_dynamodb::Client::new(&aws), config::var("TABLE")?),
        s3: aws_sdk_s3::Client::new(&aws),
        ses: aws_sdk_sesv2::Client::new(&aws),
        bucket: config::var("BUCKET")?,
        from: config::var("EMAIL_FROM").ok().filter(|v| !v.is_empty()),
        main_email: config::var("EMAIL_TO")?,
        tz: config::var("TIMEZONE")?.parse()?,
        app_url: config::var("APP_URL")?,
    };
    let sender = &sender;
    lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| async move {
        // {"force": true} sends the next image of every folder right away, whatever happened today.
        let force = event.payload["force"] == json!(true);
        let result = if force {
            sender.run_now(Utc::now()).await
        } else {
            sender.run_daily(Utc::now()).await
        };
        match result {
            Ok(sent) => {
                tracing::info!(?sent, force, "run finished");
                Ok(json!({ "sent": sent }))
            }
            Err(e) => {
                tracing::error!("{e:#}");
                Err(Error::from(format!("{e:#}")))
            }
        }
    }))
    .await
}
