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
    let to = config::var("EMAIL_TO")?;
    let sender = Sender {
        store: Store::new(aws_sdk_dynamodb::Client::new(&aws), config::var("TABLE")?),
        s3: aws_sdk_s3::Client::new(&aws),
        ses: aws_sdk_sesv2::Client::new(&aws),
        bucket: config::var("BUCKET")?,
        from: config::var("EMAIL_FROM").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| to.clone()),
        to,
        tz: config::var("TIMEZONE")?.parse()?,
    };
    let sender = &sender;
    lambda_runtime::run(service_fn(move |event: LambdaEvent<Value>| async move {
        // {"force": true} sends the next image right away, whatever happened today.
        let force = event.payload["force"] == json!(true);
        let result = if force {
            sender.send_next(Utc::now()).await
        } else {
            sender.run_daily(Utc::now()).await
        };
        match result {
            Ok(outcome) => {
                tracing::info!(?outcome, force, "run finished");
                Ok(json!({ "outcome": format!("{outcome:?}") }))
            }
            Err(e) => {
                tracing::error!("{e:#}");
                Err(Error::from(format!("{e:#}")))
            }
        }
    }))
    .await
}
