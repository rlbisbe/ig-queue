# ig-queue

Emails you one image per folder a day, with its text, ready to post on Instagram by hand.

- `sender` Lambda: runs at 09:00 Europe/Madrid, Monday to Saturday. For each folder, it emails the first pending image by name and moves it to history.
- `app` Lambda: web UI and API behind a password, on a Function URL.
- DynamoDB holds the queue and history. S3 holds the files.

## Deploy

GitHub deploys every push to `main`. The one-time setup, and everything else about AWS, is in [`infra/README.md`](infra/README.md).

## Avoiding the spam folder

By default the email is sent from `EmailTo` to itself. For Gmail and similar addresses that fails DMARC and can land in spam.
Verify a domain you own in SES (DKIM) and set the `EMAIL_FROM` secret to an address on it, or add a mail filter.

## Behaviour

- Every image is in one folder. General is always there; the others can be created, renamed and deleted. Deleting one moves its images to General.
- An image without text of its own is sent with the default text of its folder, or with General's if the folder has none.
- An empty folder sends nothing. If all of them are empty, one email says so.
- Names sort by number: `2.jpg` goes before `10.jpg`. Case is ignored.
- The next image is worked out on every run. A new `003.jpg` goes next even if `010.jpg` was already sent.
- At most one scheduled image per folder and local day. If one fails, the other folders are still sent. The image stays in the queue, Lambda retries twice, then SNS alerts you.
- The history shows the last 30 images sent, with the text they were sent with. Older ones stay in the table.
- If the email goes out but the database update fails after it, the retry sends the same image again.
- JPEG, PNG and WebP, up to 20 MB. Text up to 2,200 characters, Instagram's limit.
- Changing the password logs everyone out.
- Deleting the stack keeps the table and the bucket.

## Tests

```sh
cargo test
```
