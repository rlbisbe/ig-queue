# ig-queue

Emails you one image a day with its text, ready to post on Instagram by hand.

- `sender` Lambda: runs at 09:00 Europe/Madrid, emails the first pending image by name, moves it to history.
- `app` Lambda: web UI and API behind a password, on a Function URL.
- DynamoDB holds the queue and history. S3 holds the files.

## Deploy

Needs Rust, [cargo-lambda](https://www.cargo-lambda.info), the SAM CLI and AWS credentials.
Run everything in the same region.

1. Create the login password (16 characters or more):

   ```sh
   read -rs PW && aws ssm put-parameter --name /ig-queue/password --type SecureString --value "$PW"; unset PW
   ```

2. Build and deploy:

   ```sh
   cargo lambda build --release --arm64
   sam deploy --guided --stack-name ig-queue --capabilities CAPABILITY_IAM
   ```

   Set `EmailTo` to your address. Answer yes when SAM warns that `AppFunction` has no authentication:
   the app does its own login. Don't run `sam build`; the template points at the cargo-lambda output.

3. Click the links in the two emails AWS sends you: one verifies the address in SES, the other subscribes you to failure alerts.

4. Open the `AppUrl` output, upload an image and test the email:

   ```sh
   aws lambda invoke --function-name <SenderFunctionName> \
     --cli-binary-format raw-in-base64-out --payload '{"force": true}' /dev/stdout
   ```

   `force` sends the next image now and moves it to history. It doesn't count as the daily run.

If `EmailTo` is already an SES identity in that region, delete the `EmailIdentity` resource from the template first.

## Avoiding the spam folder

By default the email is sent from `EmailTo` to itself. For Gmail and similar addresses that fails DMARC and can land in spam.
Verify a domain you own in SES (DKIM) and set `EmailFrom` to an address on it, or add a mail filter.

## Behaviour

- Names sort by number: `2.jpg` goes before `10.jpg`. Case is ignored.
- The next image is worked out on every run. A new `003.jpg` goes next even if `010.jpg` was already sent.
- At most one scheduled image per local day. If a run fails, the image stays in the queue, Lambda retries twice, then SNS alerts you.
- If the email goes out but the database update fails after it, the retry sends the same image again.
- JPEG, PNG and WebP, up to 20 MB. Text up to 2,200 characters, Instagram's limit.
- Changing the password: overwrite the SSM parameter, then redeploy or wait for the Lambda to recycle. It logs everyone out.
- Deleting the stack keeps the table and the bucket.

## Tests

```sh
cargo test
```
