#!/usr/bin/env bash
# Puts the app on a subdomain of yours. Run it in AWS CloudShell: see infra/README.md.
# It can be stopped and run again at any point.
set -euo pipefail

REPO=rlbisbe/ig-queue
STACK=ig-queue-domain
export AWS_REGION=eu-north-1 AWS_DEFAULT_REGION=eu-north-1 AWS_PAGER=""

fail() { printf '\n✗ %s\n' "$1" >&2; exit 1; }
# record HOST VALUE
record() {
  printf '\n  Type:       CNAME\n  Host name:  %s\n  Points to:  %s\n\n' "$1" "$2"
}

command -v aws >/dev/null 2>&1 || fail "The aws command isn't here. Run this in AWS CloudShell."
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

ZONE=${1:-} SUB=${2:-publicar}
[[ -n "$ZONE" ]] || read -rp "Your domain, without the subdomain (such as example.com): " ZONE
ZONE=${ZONE,,}
[[ "$ZONE" =~ ^[a-z0-9-]+(\.[a-z0-9-]+)+$ && "$SUB" =~ ^[a-z0-9-]+$ ]] || fail "That isn't a domain."
NAME=$SUB.$ZONE
read -rp "The app will be at https://$NAME. Right? [y/N] " REPLY
[[ "$REPLY" =~ ^[YySs] ]] || fail "Stopped. Nothing was changed."

certificate() { aws acm describe-certificate --certificate-arn "$CERT" --query "Certificate.$1" --output text; }

CERT=$(aws acm list-certificates --certificate-statuses PENDING_VALIDATION ISSUED \
  --query "CertificateSummaryList[?DomainName=='$NAME'] | [0].CertificateArn" --output text)
if [[ "$CERT" != arn:* ]]; then
  CERT=$(aws acm request-certificate --domain-name "$NAME" --validation-method DNS --query CertificateArn --output text)
fi

# AWS takes a few seconds to make up the record.
VALUE=None
for _ in {1..20}; do
  VALUE=$(certificate 'DomainValidationOptions[0].ResourceRecord.Value')
  [[ "$VALUE" == None ]] || break
  sleep 3
done
[[ "$VALUE" != None ]] || fail "AWS hasn't given the record yet. Run this again in a minute."
HOST=$(certificate 'DomainValidationOptions[0].ResourceRecord.Name')
HOST=${HOST%.}

printf '\n1 of 2. The certificate. Add this DNS record to %s, and keep it: AWS renews with it.\n' "$ZONE"
record "${HOST%".$ZONE"}" "${VALUE%.}"
if [[ "$(certificate Status)" != ISSUED ]]; then
  echo "Waiting for AWS to see it. It usually takes minutes, sometimes hours."
  echo "You can stop with Ctrl-C and run this again later."
  while true; do
    case "$(certificate Status)" in
      ISSUED) break ;;
      PENDING_VALIDATION) printf . ; sleep 15 ;;
      *) fail "AWS refused the certificate: $(certificate FailureReason)" ;;
    esac
  done
  echo
fi
echo "✓ The certificate is ready"

HERE=$(dirname "${BASH_SOURCE[0]}")
if [[ -f "$HERE/domain.yaml" ]]; then
  cp "$HERE/domain.yaml" "$WORK/domain.yaml"
else
  curl -fsSL "https://raw.githubusercontent.com/$REPO/main/infra/domain.yaml" -o "$WORK/domain.yaml"
fi
aws cloudformation deploy --stack-name $STACK --template-file "$WORK/domain.yaml" --no-fail-on-empty-changeset \
  --parameter-overrides "DomainName=$NAME" "CertificateArn=$CERT" ||
  fail "The stack $STACK failed: its events in CloudFormation say why. If it's in ROLLBACK_COMPLETE, delete it there before trying again."
TARGET=$(aws cloudformation describe-stacks --stack-name $STACK \
  --query "Stacks[0].Outputs[?OutputKey=='Target'].OutputValue" --output text)

printf '\n2 of 2. The address. Add this DNS record too:\n'
record "$SUB" "$TARGET"
echo "Waiting for the app to answer there. You can stop with Ctrl-C: it will work once the record is seen."
until [[ "$(curl -fsS --max-time 25 "https://$NAME" 2>/dev/null)" == *"Cola de Instagram"* ]]; do printf . ; sleep 15; done
printf '\n✓ The app is at https://%s\n' "$NAME"
printf '\nFor the emails to link to it, save this as the GitHub secret APP_URL, then run the Deploy workflow:\n'
printf '  https://%s\n  https://github.com/%s/settings/secrets/actions/new\n' "$NAME" "$REPO"
