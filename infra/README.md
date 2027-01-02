# Hosting on AWS

Every push to `main` that passes the tests is deployed by GitHub to `eu-north-1`. There is one site and no test stage.

| File | What it does | Who runs it |
|---|---|---|
| `infra/bootstrap.yaml` | GitHub's deploy role, the roles of the functions and the schedule, the package bucket | you, once, and again if permissions change |
| `infra/setup.sh` | Guides you through the setup below | you, once |
| `infra/domain.yaml`, `infra/domain.sh` | A custom domain, optional | you, once |
| `template.yaml` | Functions, table, image bucket, schedule, alerts, logs | GitHub |

No AWS keys are stored: GitHub gets credentials that last an hour, for this repository's `main` only.

## Setup, once

A script takes you through all of it, checks each step and can be run again if you stop halfway. Open **CloudShell**,
the terminal in the AWS console, as an administrator, and paste:

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/rlbisbe/ig-queue/main/infra/setup.sh)
```

### The same by hand

The `aws` commands go in CloudShell too, which is already signed in as you.

1. **The bootstrap stack.** It expects the account to have GitHub as an identity provider already.
   If it doesn't, add `--parameter-overrides CreateGitHubProvider=yes` to the second command.

   ```bash
   curl -fsSLO https://raw.githubusercontent.com/rlbisbe/ig-queue/main/infra/bootstrap.yaml
   ```

   ```bash
   aws cloudformation deploy --region eu-north-1 --stack-name ig-queue-bootstrap --template-file bootstrap.yaml --capabilities CAPABILITY_NAMED_IAM
   ```

2. **The login password**, 16 characters or more. It asks for it without showing it.

   ```bash
   read -rs PW && aws ssm put-parameter --region eu-north-1 --name /ig-queue/password --type SecureString --value "$PW"; unset PW
   ```

3. **Connect GitHub.** This shows the name of the deploy role:

   ```bash
   aws cloudformation describe-stacks --region eu-north-1 --stack-name ig-queue-bootstrap --query 'Stacks[0].Outputs[0].OutputValue' --output text
   ```

   In the repository, under **Settings > Secrets and variables > Actions > New repository secret**, add:

   - `AWS_DEPLOY_ROLE_ARN`: what the command showed.
   - `EMAIL_TO`: the address of the first account, which also gets the alerts.
   - `EMAIL_FROM`, optional: a sender on a domain verified in SES. See "Avoiding the spam folder" in the [README](../README.md).

   They are secrets because the repository is public, and so are its deployment logs.

4. **Deploy:** **Actions > Deploy > Run workflow**, on `main`.

5. **Confirm the address.** AWS sends two emails to `EMAIL_TO`. Click the link in both: one lets the app send from
   that address, the other subscribes it to the alerts. The first link expires after 24 hours.

6. **Open the site.** This shows its address:

   ```bash
   aws cloudformation describe-stacks --region eu-north-1 --stack-name ig-queue --query "Stacks[0].Outputs[?OutputKey=='AppUrl'].OutputValue" --output text
   ```

## A domain of your own

Optional. In CloudShell, this asks for the domain and shows two CNAME records to add where its DNS is managed: one proves
to AWS that it's yours, the other points `publicar.<domain>` at the app.

```bash
bash <(curl -fsSL https://raw.githubusercontent.com/rlbisbe/ig-queue/main/infra/domain.sh)
```

Then save `https://publicar.<domain>` as the GitHub secret `APP_URL` and run the **Deploy** workflow: the emails end with
a link to the app, and without the secret it is the AWS address.

The AWS address keeps working. A phone that installed the app from it has to install it again from the new one.

## Day to day

- **Try the email.** This sends the next image of every folder of every account now and moves them to the history. It doesn't count as the daily run.

  ```bash
  aws lambda invoke --region eu-north-1 --function-name ig-queue-sender --cli-binary-format raw-in-base64-out --payload '{"force": true}' /dev/stdout
  ```

- **Change the password:** repeat step 2 with `--overwrite`, then make the function read it again. It logs everyone out.

  ```bash
  aws lambda update-function-configuration --region eu-north-1 --function-name ig-queue-app --description "Password changed $(date +%F)" --query LastUpdateStatus
  ```

- **Days and time:** `PostTime` in `template.yaml`. Once deployed, AWS keeps the value it has: to change it, also add
  `"PostTime=..."` to `--parameter-overrides` in `.github/workflows/deploy.yml`.
- **Logs:** `aws logs tail /aws/lambda/ig-queue-sender --region eu-north-1 --since 1d`, or `ig-queue-app`.
- **Change permissions:** edit `bootstrap.yaml` and run step 1 again.

## If something fails

- **"Falta un permiso en AWS para añadir correos" in the app:** the bootstrap stack is older than the accounts. Run step 1 again.
- **`Not authorized to perform sts:AssumeRoleWithWebIdentity`:** the run didn't come from `main`, or `GitHubSubject` in
  the bootstrap stack doesn't match the repository exactly.
- **The very first deployment fails:** it leaves the stack in `ROLLBACK_COMPLETE`. Delete it in CloudFormation before
  trying again. The table and the image bucket it made are kept, empty: delete those too.
- **`EmailIdentity` already exists:** the address is already verified in SES in that region. Delete that resource
  from `template.yaml`.
