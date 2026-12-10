# Live provider tests

Real calls to Resend's sandbox and Meta's WhatsApp test number. They check
what the recorded fixtures cannot: that today's APIs accept our requests and
answer the way the code expects.

They build only with `--features live` and do nothing unless
`MILD_LIVE_TESTS=1` (or `MILD_LIVE_TEST=1`) is set. `ci.sh` builds them but
unsets both variables, so CI never calls a provider.

## Keys: environment only

Put keys in your shell's environment for one run, never in a file. The tests
fail if the value of `RESEND_API_KEY` or `WHATSAPP_ACCESS_TOKEN` appears in
any file of the project (`.env` included; `target/` and `.dev-db/` are not
searched), and never print them.

```sh
read -rs RESEND_API_KEY && export RESEND_API_KEY          # paste, Enter
read -rs WHATSAPP_ACCESS_TOKEN && export WHATSAPP_ACCESS_TOKEN
export WHATSAPP_PHONE_NUMBER_ID=...    # the test number's id
export MILD_LIVE_WHATSAPP_TO=+62...    # your phone

MILD_LIVE_TESTS=1 cargo nextest run -p mild-notify --features live -E 'binary(live)' --no-capture
```

Only one provider: add `& test(email)` or `& test(whatsapp)` to the filter.
A test whose provider's variables are missing fails and says which to set.

## What they send

| test | calls | costs |
|---|---|---|
| `email::resend_sandbox_delivers_a_message_sent_through_the_outbox` | `send()` → worker → Resend, to `delivered@resend.dev`; then polls `GET /emails/{id}` until Resend reports `delivered` | 1 email of the daily quota |
| `email::resend_rejecting_the_key_is_a_provider_problem_not_the_message` | `POST /emails` with a made-up key: must be a transient (provider) error | nothing sent |
| `whatsapp::whatsapp_test_number_sends_the_hello_world_template` | the `hello_world` template to `MILD_LIVE_WHATSAPP_TO`; checks the `wamid` and that the stored answer is masked | 1 test message (free on the test number) |
| `whatsapp::whatsapp_rejecting_the_token_is_a_provider_problem_not_the_message` | a made-up token: must be a transient error with code 190 | nothing sent |

## Variables

| variable | |
|---|---|
| `RESEND_API_KEY` | required for the email tests. A *full access* key also lets the test confirm delivery; with a *sending access* key it stops after Resend accepts the email, and says so |
| `RESEND_FROM` | default `onboarding@resend.dev` (works on any account) |
| `MILD_LIVE_EMAIL_TO` | default `delivered@resend.dev` |
| `WHATSAPP_ACCESS_TOKEN` | required for the WhatsApp tests; the temporary token from the app's *WhatsApp → API Setup* page works (24 h) |
| `WHATSAPP_PHONE_NUMBER_ID` | required: the test number's *Phone number ID* on the same page |
| `MILD_LIVE_WHATSAPP_TO` | required: a phone added to the test number's recipient list (*To* on that page) |
| `MILD_LIVE_WHATSAPP_TEMPLATE`, `MILD_LIVE_WHATSAPP_LANGUAGE` | default `hello_world`, `en_US` |
| `MILD_LIVE_WAIT_SECS` | how long to wait for Resend to report delivery, default 60 |
| `RESEND_BASE_URL`, `WHATSAPP_GRAPH_URL` | point the tests at a local stand-in for a dry run |

Meta error 131030 means the phone is not in the test number's recipient
list; 190 means the token expired.
