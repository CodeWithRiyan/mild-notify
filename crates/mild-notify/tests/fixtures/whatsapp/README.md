# WhatsApp Cloud API fixtures

These are recorded shapes of the WhatsApp Cloud API (Meta Graph API). The
wiremock and webhook tests in `tests/whatsapp.rs` and `tests/webhooks.rs` use
them.

- `send_template_200.json`, `error_*.json`: responses to
  `POST /{version}/{phone_number_id}/messages`, as
  `{ "status", "headers", "body" }`.
- `webhook_status_{sent,delivered,read,failed}.json`: webhook request bodies,
  byte for byte as Meta POSTs them. The signature covers these exact bytes,
  so do not reformat these files.
- `webhook_signatures.json`: the `X-Hub-Signature-256` header for each
  webhook body, using the mock app secret. It was computed outside the code
  under test, with `openssl dgst -sha256 -hmac mock_app_secret_0000 -r <file>`.
  If you edit a webhook file, recompute it.

All four status webhooks describe the same message (the `wamid` that
`send_template_200.json` returns). `sent`, `delivered` and `read` are its
normal life; `failed` is the alternative ending.

## Where they come from

The sandbox these were written in could not reach developers.facebook.com.
The shapes follow the models and test payloads of two Rust clients for the
Cloud API:

- `whatsapp-business-rs` 0.5.0: webhook payloads, status values,
  `MetaError`, and `X-Hub-Signature-256` checking (`src/rest/server.rs`,
  `src/server.rs`, `src/lib.rs`).
- `whatsapp-cloud-api` 0.5.5: the send response (`MessageResponse`) and
  status webhooks (`src/models/webhooks.rs`).

They also follow Meta's published examples as I remember them (the
`wamid.` id format, string `timestamp`s, `biz_opaque_callback_data`,
`pricing`). The ids, phone numbers and error texts are representative, not
captured from live traffic. Check these against:

- https://developers.facebook.com/docs/whatsapp/cloud-api/webhooks/payload-examples
- https://developers.facebook.com/docs/whatsapp/cloud-api/support/error-codes
- https://developers.facebook.com/docs/graph-api/webhooks/getting-started#verification-requests

## What the API looks like

**Sending.** `POST https://graph.facebook.com/{version}/{phone_number_id}/messages`,
`Authorization: Bearer <access token>`. The clients default to v24.0 and
v26.0. Business-initiated messages must be template messages:

```json
{ "messaging_product": "whatsapp", "recipient_type": "individual", "to": "6281234567890",
  "type": "template",
  "template": { "name": "order_shipped", "language": { "code": "id" },
                "components": [{ "type": "body", "parameters": [
                  { "type": "text", "parameter_name": "name", "text": "Ada" } ] }] },
  "biz_opaque_callback_data": "<our message id>" }
```

`parameter_name` requires templates created with named parameters. Success
returns `messages[0].id`, the `wamid` that every later status webhook refers
to. Errors return `{"error": {"message", "type", "code", "error_subcode"?,
"error_data": {"details"}, "fbtrace_id"}}`.

**Status webhooks.** A POST to the webhook URL, with
`entry[].changes[].value.statuses[]`. Each status has `id` (the wamid),
`status`, `timestamp` (unix seconds; a string in Meta's examples, a number in
some client tests, so both are accepted), `recipient_id`,
`biz_opaque_callback_data` (whatever we sent), and `pricing`/`conversation`
(these vary by pricing model and API version, and are ignored). A failed
status also has `errors[]` (`code`, `title`, `message`, `error_data.details`,
`href`). One POST can carry several statuses, also for several messages.

Statuses are `sent`, `delivered`, `read`, `failed`, plus rarer values that
mild-notify ignores: `accepted` (seen in send responses), `deleted`, `warning`.
Meta does not promise ordering. `read` can arrive before `delivered`, and a
POST is retried if the endpoint does not answer 2xx.

**Signature.** `X-Hub-Signature-256: sha256=<hex HMAC-SHA256(app secret, raw body)>`.

**Verification.** When the webhook is configured, Meta sends
`GET ?hub.mode=subscribe&hub.verify_token=<token>&hub.challenge=<n>` and
expects `<n>` back with status 200.

## How mild-notify maps them

Statuses are written into `notify_deliveries`, and a status never moves
backwards:

| webhook status | `notify_deliveries` | rank |
|---|---|---|
| `sent` | `status = sent` (already set when the API accepted the message) | 1 |
| `delivered` | `status = delivered`, `delivered_at` | 2 |
| `read` | `status = read`, `read_at` (and `delivered_at` if still empty) | 3 |
| `failed` | `status = failed`, `error`, `error_at` | 3 |

An update applies only if its rank is higher than the current one. `read`
and `failed` both end the message's life, and whichever arrives first wins.

How send errors are classified (message problem = permanent, not retried, no
other provider tried; provider problem = transient):

| code | meaning | class |
|---|---|---|
| 131026, 131049, 131050, 131051 | undeliverable / not delivered for engagement / user opted out / unsupported type | message |
| 131008, 131009, 132000, 132001, 132005, 132007, 132012, 132015, 132016, 100 | template or parameter problem | message |
| 131021, 131030, 130472 | recipient is sender / not in allowed list / experiment | message |
| 0, 190, 3, 10, 200-299 | auth or permission | provider |
| 4, 80007, 130429, 131048, 131056 | rate limits | provider |
| 131000, 131016, 131031, 131042, 131045, 133010, 368 | service, account, payment or registration problems | provider |
| anything else | | provider (retried with backoff) |
