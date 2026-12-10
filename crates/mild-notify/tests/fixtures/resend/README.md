# Resend API fixtures

Recorded shapes of Resend's `POST /emails` responses, used by the wiremock
tests in `tests/providers.rs` and `tests/failover.rs`. Each file is one HTTP
response:

```json
{ "status": 200, "headers": { "content-type": "application/json" }, "body": { ... } }
```

## Where they come from

The sandbox these were written in could not reach resend.com. They follow
Resend's API reference as encoded in the official Rust SDK, `resend-rs`
0.35.1 (`src/emails.rs`, `src/error.rs`, `src/config.rs`). That SDK's test
suite checks its error list against https://resend.com/docs/api-reference/errors.
When the live docs are reachable, check these against:

- https://resend.com/docs/api-reference/emails/send-email
- https://resend.com/docs/api-reference/errors
- https://resend.com/docs/dashboard/emails/idempotency-keys

The `status` and `name` values come from that error list. The `message`
texts are representative, not copied from live responses. mild-notify
never matches on `message`, only on `status` and `name`.

## What the API looks like

Request: `POST https://api.resend.com/emails` with
- `Authorization: Bearer re_...`
- `Content-Type: application/json`
- optional `Idempotency-Key: <1-256 chars>` (a repeat with the same key and
  payload returns the first result instead of sending again; the key is kept
  for 24 hours)
- body: `from` ("Name <addr>"), `to` (string or up to 50 addresses),
  `subject`, `text` and/or `html`, optional `headers` (object), `tags`
  (`[{ "name", "value" }]`, ASCII letters, digits, `_` and `-` only),
  `reply_to`, `cc`, `bcc`, `scheduled_at`.

Success: `200 {"id": "<email id>"}`.

Errors: `{"statusCode": <u16>, "message": "<text>", "name": "<error name>"}`;
a 429 also carries `ratelimit-limit`, `ratelimit-remaining`, `ratelimit-reset`
(and `retry-after`) headers.

| status | name | mild-notify treats it as |
|---|---|---|
| 400 | `invalid_idempotency_key`, `validation_error` | provider problem (retry, next provider) |
| 401 | `missing_api_key`, `restricted_api_key` | provider problem |
| 403 | `validation_error` (e.g. domain not verified), `invalid_permission`, `suspended_api_key` | provider problem |
| 404 / 405 | `not_found`, `method_not_allowed` | provider problem (wrong base URL) |
| 409 | `concurrent_idempotent_requests`, `resource_locked` | provider problem (retry later) |
| 409 | `invalid_idempotent_request` | message problem (same key, different payload) |
| 422 | `validation_error`, `invalid_parameter`, `invalid_attachment` | message problem (not retried) |
| 422 | `missing_required_field`, `missing_required_parameter` | provider problem (our request is incomplete) |
| 429 | `rate_limit_exceeded`, `daily_quota_exceeded`, `monthly_quota_exceeded` | provider problem |
| 5xx | `application_error`, `service_unavailable`, anything else | provider problem |

"Provider problem" means a transient error: it counts toward the circuit
breaker, the pool tries the next provider, and the outbox retries later.
"Message problem" means a permanent error: no other provider is tried and
the message is marked `failed`.

## Webhooks: delivery, bounce, complaint

Resend reports what happens after `POST /emails` through webhooks. In the
Resend dashboard you create one or more webhook endpoints and pick which
events each receives. mild-notify expects three endpoints, each with its own
signing secret:

| mild-notify route | subscribe it to | secret |
|---|---|---|
| `POST /webhooks/resend/delivery` | `email.sent`, `email.delivered`, `email.delivery_delayed`, `email.failed` | `RESEND_WEBHOOK_SECRET_DELIVERY` |
| `POST /webhooks/resend/bounce` | `email.bounced`, `email.suppressed` | `RESEND_WEBHOOK_SECRET_BOUNCE` |
| `POST /webhooks/resend/complaint` | `email.complained` | `RESEND_WEBHOOK_SECRET_COMPLAINT` |

(`RESEND_WEBHOOK_SECRET` is used for any route without its own secret.)

### Triggering them

Resend's test addresses make the events happen without harming your
sending reputation (documented by Resend; from memory, please check against
https://resend.com/docs/dashboard/emails/send-test-emails):

- `delivered@resend.dev`: `email.sent`, then `email.delivered`
- `bounced@resend.dev`: `email.sent`, then `email.bounced` (hard bounce)
- `complained@resend.dev`: `email.sent`, `email.delivered`, then `email.complained`

A label such as `bounced+signup@resend.dev` works the same way. The dashboard
can also resend past events to an endpoint, which is handy after fixing a
broken handler.

### Payload

```json
{ "type": "email.bounced", "created_at": "<event time, RFC 3339>",
  "data": { "email_id": "<id from POST /emails>", "message_id": "<RFC Message-ID>",
            "from": "...", "to": ["..."], "subject": "...", "created_at": "...",
            "bounce": { "type": "Permanent", "subType": "General", "message": "..." },
            "tags": { "message_id": "<our message id>", "message_type": "welcome" } } }
```

`data.email_id` is the id `POST /emails` returned, which mild-notify stores as
the delivery's `provider_message_id`. `data.tags` is an object of the tags we
sent. `bounce` appears only on `email.bounced`. `bounce.type` is `Permanent`
(hard: the address does not exist or is on a suppression list), `Transient`
(soft: mailbox full, temporary problems) or `Undetermined`. The `subType`
values (`General`, `Suppressed`, `MailboxFull`, ...) follow Amazon SES, which
Resend sends through; the SDK models only some of them, so mild-notify never
relies on `subType`.

The shapes follow the SDK's event types and test payloads (`resend-rs`
0.35.1 `src/events.rs`). The ids, addresses and messages are representative.

### Signature (Svix)

Resend signs webhooks with Svix. Each request carries `svix-id`,
`svix-timestamp` (unix seconds) and `svix-signature` (`v1,<base64>`,
several space-separated while a secret is being rotated). The signature is
HMAC-SHA256 over `"{svix-id}.{svix-timestamp}.{raw body}"`, keyed with the
base64-decoded part of the `whsec_...` secret. Requests whose timestamp is
more than 5 minutes from now are rejected (replay protection); this follows
the `svix` crate's `Webhook::verify`.

`webhook_signatures.json` has the headers for each webhook fixture, signed
with the mock secret using `openssl`, outside the code under test. The
recorded timestamps are in the past, so tests check them with an explicit
clock; the routes themselves only accept fresh ones.

### How mild-notify handles them

| event | delivery (`provider = resend`, `provider_message_id = email_id`) | message | suppression list |
|---|---|---|---|
| `email.sent` | already `sent`: no change | | |
| `email.delivered` | `delivered`, `delivered_at` | | |
| `email.delivery_delayed` | no change (logged) | | |
| `email.bounced`, `Permanent` | `failed`, error and `error_at` | `failed` | each `to` address, reason `hard_bounce` |
| `email.bounced`, other types | `failed`, error and `error_at` | `failed` | no (soft bounces pass) |
| `email.complained` | no change | | each `to` address, reason `complaint` |
| `email.suppressed` | `failed` (Resend did not send it) | `failed` | each `to` address: `complaint` if Resend's type says so, else `hard_bounce` |
| `email.failed` | `failed` (Resend could not send it, e.g. domain not verified, quota) | `failed` | no (not the recipient's fault) |

`email.suppressed` is how the waste stops. Resend keeps its own suppression
list per account: it accepts the API call but sends nothing to an address
on it. Putting that address on mild-notify's list means later messages are
skipped before any API call, so they no longer use Resend quota.

`email.suppressed` carries `data.suppressed` (`message`, `type`), and
`email.failed` carries `data.failed` (`reason`); these shapes follow the SDK's
`Suppressed` and `Failed` types. The texts are representative.

Deliveries never move backwards (see the WhatsApp fixtures README). An
address is suppressed even if the email is unknown (e.g. sent by another
system through the same Resend account): the address bounced either way.
