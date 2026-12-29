# ig-queue

Emails you one image a day with its text, ready to post on Instagram by hand.

- `sender` Lambda: runs at 09:00 Europe/Madrid, emails the first pending image by name, moves it to history.
- `app` Lambda: web UI and API behind a password, on a Function URL.
- DynamoDB holds the queue and history. S3 holds the files.

## Deploy

GitHub deploys every push to `main`. The one-time setup, and everything else about AWS, is in [`infra/README.md`](infra/README.md).

## Avoiding the spam folder

By default the email is sent from `EmailTo` to itself. For Gmail and similar addresses that fails DMARC and can land in spam.
Verify a domain you own in SES (DKIM) and set the `EMAIL_FROM` secret to an address on it, or add a mail filter.

## Behaviour

- Names sort by number: `2.jpg` goes before `10.jpg`. Case is ignored.
- The next image is worked out on every run. A new `003.jpg` goes next even if `010.jpg` was already sent.
- At most one scheduled image per local day. If a run fails, the image stays in the queue, Lambda retries twice, then SNS alerts you.
- If the email goes out but the database update fails after it, the retry sends the same image again.
- JPEG, PNG and WebP, up to 20 MB. Text up to 2,200 characters, Instagram's limit.
- Changing the password logs everyone out.
- Deleting the stack keeps the table and the bucket.

## Tests

```sh
cargo test
```
