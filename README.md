# ig-queue

Emails you one image per folder a day, for one or more accounts, with its text, ready to post on Instagram by hand.

- `sender` Lambda: runs at 09:00 Europe/Madrid, Monday to Saturday. For each folder, it emails the first pending image by name and moves it to history.
- `app` Lambda: web UI and API behind a password, on a Function URL.
- DynamoDB holds the queue and history. S3 holds the files.

## Deploy

GitHub deploys every push to `main`. The one-time setup, and everything else about AWS, is in [`infra/README.md`](infra/README.md).

## Avoiding the spam folder

By default the email is sent from `EmailTo` to itself. For Gmail and similar addresses that fails DMARC and can land in spam.
Verify a domain you own in SES (DKIM) and set the `EMAIL_FROM` secret to an address on it, or add a mail filter.

## Behaviour

- The user guide, in Spanish, is at `/guia`, open to anyone. The app links to its sections. Its pictures use sample data.
- All accounts share the password. Each has its own address, folders, queue and history. The first one uses the address of the deployment until you edit it; it can't be deleted.
- AWS sends a link to the address of a new account. Nothing is sent to it until its owner opens the link.
- An account can be deleted once its queue is empty. Its history stays in the table.
- Failure alerts go to the address of the deployment only.
- Every image is in one folder. General is always there; the others can be created, renamed and deleted. Deleting one moves its images to General.
- An image without text is sent as `(sin texto)`.
- An empty folder sends nothing. If all the folders of an account are empty, one email says so.
- Names sort by number: `2.jpg` goes before `10.jpg`. Case is ignored.
- The next image is worked out on every run. A new `003.jpg` goes next even if `010.jpg` was already sent.
- At most one scheduled image per folder and local day. If one fails, the other folders are still sent. The image stays in the queue, Lambda retries twice, then SNS alerts you.
- On a phone it installs like an app: in Safari, Share → Add to Home Screen; in Chrome, menu → Install app. It asks for the password once more.
- Each device keeps a copy of the lists and thumbnails, so the app opens at once and can be read without a connection. Changes need one. Logging out deletes the copy.
- The history shows the last 30 images sent, with the text they were sent with. Older ones stay in the table.
- If the email goes out but the database update fails after it, the retry sends the same image again.
- JPEG, PNG and WebP, up to 20 MB. Text up to 2,200 characters, Instagram's limit.
- Changing the password logs everyone out.
- Deleting the stack keeps the table and the bucket.

## Tests

```sh
cargo test
```
