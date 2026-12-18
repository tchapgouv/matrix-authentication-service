# Tchap Modifications — Matrix Authentication Service Fork

This file documents all Tchap-specific modifications to the upstream
`element-hq/matrix-authentication-service` project.

- **Upstream**: https://github.com/element-hq/matrix-authentication-service
- **Fork**: https://github.com/tchapgouv/matrix-authentication-service
- **Branch**: `main_tchap`
- **tag**: v1.31.0-1.22.0

## How Tchap modifications are tagged

Every Tchap-specific code change in upstream files is enclosed between
`:tchap:` and `:tchap: end` (or `:tchap:end`) comment tags. These tags must
**never** be removed during upstream merges. Files that exist only in the
Tchap fork (e.g. `crates/tchap/**`, `tchap/resources/**`, `frontend/tchap/**`)
do not need tags.

## Feature map

| # | Feature | Main files |
|---|---|---|
| 1 | Tchap core library | `crates/tchap/src/lib.rs`, `crates/tchap/src/identity_client.rs`, `crates/tchap/src/test_utils.rs`, `Cargo.toml` |
| 2 | Tchap configuration | `crates/config/src/sections/mod.rs`, `crates/cli/src/app_state.rs`, `crates/cli/src/commands/server.rs`, `crates/data-model/src/lib.rs` |
| 3 | Email-based registration | `crates/handlers/src/views/register/password.rs`, `crates/handlers/src/views/register/steps/finish.rs`, `frontend/src/entrypoints/register/PasswordCreationDoubleInput.tsx`, `tchap/resources/templates/pages/register/**` |
| 4 | Email gating on login and recovery | `crates/handlers/src/views/login.rs`, `crates/handlers/src/views/recovery/start.rs` |
| 5 | SSO account reactivation | `crates/handlers/src/upstream_oauth2/link.rs` (reactivation logic) |
| 6 | SSO linking by email | `crates/handlers/src/upstream_oauth2/link.rs` (email matching), `crates/handlers/src/upstream_oauth2/template.rs`, `tchap/resources/templates/pages/sso.html`, `tchap/resources/templates/pages/upstream_oauth2/do_register.html` |
| 7 | Kill sessions admin API | `crates/handlers/src/admin/v1/users/kill_sessions.rs`, `crates/handlers/src/admin/v1/users/mod.rs`, `crates/handlers/src/admin/v1/mod.rs` |
| 8 | Consent page email and index link | `crates/handlers/src/oauth2/authorization/consent.rs`, `crates/handlers/src/views/index.rs`, `crates/templates/src/context.rs`, `tchap/resources/templates/pages/consent.html` |
| 9 | Branding (templates) | `tchap/resources/templates/base.html`, `tchap/resources/templates/app.html`, `tchap/resources/templates/pages/**` |
| 10 | Frontend customizations | `frontend/index.html`, `frontend/src/components/Layout/Layout.tsx`, `frontend/src/routes/_account.index.tsx`, `frontend/src/routes/password.recovery.index.tsx`, `frontend/src/routes/reset-cross-signing.tsx`, `frontend/src/routes/reset-cross-signing.index.tsx`, `frontend/src/utils/password_complexity/index.ts`, `frontend/knip.config.ts`, `frontend/tests/routes/reset-cross-signing.test.tsx` |
| 11 | Cookies | `crates/axum-utils/src/cookies.rs` |
| 12 | Build and CI | `.github/workflows/build_tchap.yaml`, `.github/workflows/build.yaml`, `.github/workflows/ci.yaml`, `Dockerfile` |
| 13 | Handler wiring and test state | `crates/handlers/src/lib.rs`, `crates/handlers/src/test_utils.rs` |
| 14 | GraphQL user mutations | `crates/handlers/src/graphql/mutations/user.rs` |
| 15 | OIDC end session endpoint | `crates/handlers/src/oauth2/end_session.rs`, `crates/handlers/src/oauth2/mod.rs`, `crates/handlers/src/oauth2/discovery.rs`, `crates/router/src/endpoints.rs`, `crates/handlers/src/lib.rs` |
| 16 | Deactivated account recovery email | `crates/tasks/src/recovery.rs`, `crates/tchap/src/recovery_email.rs`, `crates/templates/src/lib.rs`, `crates/templates/src/context.rs`, `crates/email/src/mailer.rs`, `templates/emails/recovery_deactivated.*`, `tchap/resources/templates/emails/recovery_deactivated.*` |
| 17 | ProConnect-only registration | `policies/register/register_proconnect.rego`, `crates/policy/src/lib.rs`, `crates/handlers/src/views/register/mod.rs`, `crates/templates/src/context.rs`, `tchap/resources/templates/pages/register/index.html`, `tchap/resources/translations/{fr,en}.json` |
| 18 | Optional policy data reload kill switch | `crates/cli/src/util.rs` |
| 19 | ProConnect-only login (password gating by email domain) | `policies/login/login_proconnect.rego`, `crates/policy/src/lib.rs`, `crates/handlers/src/views/login.rs`, `crates/tchap/src/lib.rs`, `crates/templates/src/context.rs`, `tchap/resources/templates/pages/login.html`, `tchap/resources/translations/{fr,en}.json` |
| 20 | SSO email/displayname sync on login (feature-flagged) | `crates/handlers/src/upstream_oauth2/link.rs`, `crates/config/src/sections/tchap.rs`, `crates/data-model/src/tchap_config.rs`, `crates/cli/src/commands/server.rs`, `crates/tchap/src/test_utils.rs`, `tchap/conf/config.yaml.j2` |

## Detail sections

### 1. Tchap core library

A dedicated crate containing Tchap-specific business logic: email-to-MXID
conversion, email-to-display-name generation, email server validation (checks
whether an email is allowed on the current server by querying the identity
server), user search by email with configurable fallback rules, and the
identity server HTTP client. Test helpers provide a default configuration for
unit tests.

Files:
- [crates/tchap/src/lib.rs](../crates/tchap/src/lib.rs) (email conversion, server validation, user search)
- [crates/tchap/src/identity_client.rs](../crates/tchap/src/identity_client.rs) (identity server HTTP client)
- [crates/tchap/src/test_utils.rs](../crates/tchap/src/test_utils.rs) (test configuration)
- [Cargo.toml](../Cargo.toml) (tchap crate registration + dependency pin)

### 2. Tchap configuration

Adds a Tchap-specific configuration section to the MAS configuration system.
The runtime `TchapConfig` type holds the identity server URL, email lookup
fallback rules, and a link to the Tchap web app. It is injected into the
application state and made available as an axum extractor for handlers.

Files:
- [crates/config/src/sections/tchap.rs](../crates/config/src/sections/tchap.rs) (Tchap config section definition, Tchap-only file)
- [crates/config/src/sections/mod.rs](../crates/config/src/sections/mod.rs) (tchap config submodule registration)
- [crates/data-model/src/tchap_config.rs](../crates/data-model/src/tchap_config.rs) (TchapConfig type, Tchap-only file)
- [crates/data-model/src/lib.rs](../crates/data-model/src/lib.rs) (TchapConfig re-exports)
- [crates/cli/src/app_state.rs](../crates/cli/src/app_state.rs) (AppState field + FromRef impl)
- [crates/cli/src/commands/server.rs](../crates/cli/src/commands/server.rs) (config extraction + injection)

### 3. Email-based registration

Replaces the upstream username-based registration with an email-based flow.
The email is pre-filled from the OAuth2 login hint, validated against the
identity server (wrong server, invitation required), and used to generate
both the MXID localpart and the display name automatically. The username
existence check is moved earlier and an "email in use" error page is shown
when a collision is detected, including a specific message for deactivated
accounts.

Files:
- [crates/handlers/src/views/register/password.rs](../crates/handlers/src/views/register/password.rs) (email validation, MXID/display-name generation)
- [crates/handlers/src/views/register/steps/finish.rs](../crates/handlers/src/views/register/steps/finish.rs) (email-in-use check, deactivated account flag)
- [frontend/src/components/RegisterForm/RegisterForm.tsx](../frontend/src/components/RegisterForm/RegisterForm.tsx)
- [tchap/resources/templates/pages/register/index.html](../tchap/resources/templates/pages/register/index.html) (registration page: upstream island + ProConnect button + no-JS fallback)
- [tchap/resources/templates/pages/register/steps/display_name.html](../tchap/resources/templates/pages/register/steps/display_name.html) (display name step template)
- [tchap/resources/templates/pages/register/steps/email_in_use.html](../tchap/resources/templates/pages/register/steps/email_in_use.html) (email-in-use error template)

### 4. Email gating on login and recovery

Blocks login and password recovery attempts when the user's email is mapped
to a different Matrix server. Before processing the login form or recovery
form, the handler queries the identity server to check whether the email
belongs to the current server. If not, a French error message is displayed
without revealing whether the account exists.

The "wrong server" error message is enriched with the OAuth2 `login_hint`
provided by the client (Tchap clients always send one): when available, the
checked email and the client login_hint are shown side by side, and a
specific note is added when they diverge. 

Files:
- [crates/tchap/src/lib.rs](../crates/tchap/src/lib.rs) (`wrong_server_message`, `login_hint_from_post_auth_action`)
- [crates/handlers/src/views/login.rs](../crates/handlers/src/views/login.rs) (pre-login email server check)
- [crates/handlers/src/views/recovery/start.rs](../crates/handlers/src/views/recovery/start.rs) (pre-recovery email server check)
- [crates/handlers/src/views/register/password.rs](../crates/handlers/src/views/register/password.rs) (pre-registration email server check)
- [crates/handlers/src/upstream_oauth2/link.rs](../crates/handlers/src/upstream_oauth2/link.rs) (`validate_email_for_server` on SSO account creation)
- [crates/handlers/src/views/shared.rs](../crates/handlers/src/views/shared.rs) (`QueryLoginHint::raw_login_hint` accessor)

### 5. SSO account reactivation

When a user attempts to log in via SSO (ProConnect) and an existing account
is found in a deactivated state, the flow reactivates the account on both the
homeserver and the database instead of showing a "deactivated" error page.
Reactivation can also happen at the end of the email/password registration
flow when the server configuration allows it. The stored email is preserved
rather than being overwritten by the OIDC email.

Files:
- [crates/handlers/src/upstream_oauth2/link.rs](../crates/handlers/src/upstream_oauth2/link.rs) (reactivation logic on SSO login)
- [crates/handlers/src/views/register/steps/finish.rs](../crates/handlers/src/views/register/steps/finish.rs) (reactivation at registration finish)

### 6. SSO linking by email

Replaces the upstream username-based SSO account linking with email-based
matching. When a ProConnect user logs in, the handler searches for an
existing Tchap account by email (with configurable fallback rules, e.g.
`@numerique.gouv.fr` -> `@beta.gouv.fr`). If the ProConnect email differs
from the stored Tchap email, an error page is shown to prevent account
hijacking. New accounts are only created after validating the email is
allowed on the current server. The matching is provider-agnostic: when two
upstream providers are configured side by side (e.g. during the transition
from ProConnect to its replacement), a user logging in through the second
provider with the same email address is reconciled to their existing
account, and no duplicate account is created. Custom minijinja template
filters are registered for email-to-display-name and email-to-MXID
conversion.

Files:
- [crates/handlers/src/upstream_oauth2/link.rs](../crates/handlers/src/upstream_oauth2/link.rs) (email matching, server validation, fallback rules, cross-provider reconciliation tests)
- [crates/handlers/src/upstream_oauth2/template.rs](../crates/handlers/src/upstream_oauth2/template.rs) (minijinja template filters)
- [tchap/resources/templates/pages/sso.html](../tchap/resources/templates/pages/sso.html) (SSO page template)
- [tchap/resources/templates/pages/upstream_oauth2/do_register.html](../tchap/resources/templates/pages/upstream_oauth2/do_register.html) (upstream OAuth registration template)

### 7. Kill sessions admin API

A Tchap-only admin API endpoint that forcibly terminates all OAuth2 and
compat sessions for a given user. This is used by Tchap operators to
disconnect a user from all devices.

Files:
- [crates/handlers/src/admin/v1/users/kill_sessions.rs](../crates/handlers/src/admin/v1/users/kill_sessions.rs) (endpoint handler + tests)
- [crates/handlers/src/admin/v1/users/mod.rs](../crates/handlers/src/admin/v1/users/mod.rs) (module registration)
- [crates/handlers/src/admin/v1/mod.rs](../crates/handlers/src/admin/v1/mod.rs) (route registration)

### 8. Consent page email and index link

Displays the user's email address on the OAuth2 consent page so the user
can verify which account they are consenting with. The index page is
customized to render a link to the Tchap web application.

Files:
- [crates/handlers/src/oauth2/authorization/consent.rs](../crates/handlers/src/oauth2/authorization/consent.rs) (fetch user email, pass to consent context)
- [crates/handlers/src/views/index.rs](../crates/handlers/src/views/index.rs) (pass Tchap app link to index context)
- [crates/templates/src/context.rs](../crates/templates/src/context.rs) (ConsentContext.email, IndexContext.tchap_app_link, RegisterStepsEmailInUseContext.is_deactivated)
- [tchap/resources/templates/pages/consent.html](../tchap/resources/templates/pages/consent.html) (consent page template)

### 9. Branding (templates)

Tchap-specific Jinja2 templates that override or extend the upstream web UI
with Tchap branding (header, footer, colors, layout). The base template
includes the La Suite header and footer. Email templates are also customized
for Tchap's visual identity.

Files:
- [tchap/resources/templates/base.html](../tchap/resources/templates/base.html) (La Suite header/footer)
- [tchap/resources/templates/app.html](../tchap/resources/templates/app.html) (app HTML wrapper)

### 10. Frontend customizations

Customizes the React frontend with Tchap branding and Tchap-specific
routing. The page title and favicon are set to Tchap. The layout uses Tchap
header and footer components. Custom routes handle password recovery redirect
(to the MAS welcome page) and cross-signing reset with desktop deep-link
support. A password complexity utility is included (TODO: French
dictionaries). Knip configuration excludes Tchap-only files from dead-code
analysis.

Files:
- [frontend/index.html](../frontend/index.html) (title + favicon)
- [frontend/src/components/Layout/Layout.tsx](../frontend/src/components/Layout/Layout.tsx) (Tchap header/footer)
- [frontend/src/routes/_account.index.tsx](../frontend/src/routes/_account.index.tsx) (desktop flag for cross-signing reset)
- [frontend/src/routes/password.recovery.index.tsx](../frontend/src/routes/password.recovery.index.tsx) (redirect to welcome page)
- [frontend/src/routes/reset-cross-signing.tsx](../frontend/src/routes/reset-cross-signing.tsx) (desktop search param)
- [frontend/src/routes/reset-cross-signing.index.tsx](../frontend/src/routes/reset-cross-signing.index.tsx) (desktop deep-link redirect)
- [frontend/src/utils/password_complexity/index.ts](../frontend/src/utils/password_complexity/index.ts) (TODO: French dictionaries)
- [frontend/knip.config.ts](../frontend/knip.config.ts) (exclude tchap/** from knip)
- [frontend/tests/routes/reset-cross-signing.test.tsx](../frontend/tests/routes/reset-cross-signing.test.tsx) (desktop deep-link test)

### 11. Cookies

Forces `SameSite::None` on cookies to allow the MAS to be embedded in an
iframe. The SameSite restriction is instead enforced via frame-ancestor
headers.

Files:
- [crates/axum-utils/src/cookies.rs](../crates/axum-utils/src/cookies.rs) (SameSite::None override)

### 12. Build and CI

The upstream `build.yaml` workflow is modified for Tchap:
- Triggers on `main_tchap` instead of `main`.
- Docker image is pushed to `ghcr.io/tchapgouv/matrix-authentication-service`
  instead of `ghcr.io/element-hq/matrix-authentication-service`.
- The `oci-push.vpn.infra.element.io` registry and Tailscale/Vault logins are
  disabled (`if: false`).
- Archive jobs (`build-assets`, `build-binaries`, `assemble-archives`) are
  disabled (`if: false`) — the Dockerfile builds everything internally.
- The `release` and `unstable` jobs no longer depend on `assemble-archives`
  and don't upload archive files.
- Cosign signing is gated on `refs/heads/main_tchap` instead of
  `refs/heads/main`.
- Multi-arch builds (amd64 + arm64) are preserved.

The previous standalone `build_tchap.yaml` is kept as a disabled backup
(`workflow_dispatch` only).

Files:
- [.github/workflows/build.yaml](../.github/workflows/build.yaml) (Tchap CI modifications)
- [.github/workflows/build_tchap.yaml](../.github/workflows/build_tchap.yaml) (disabled backup)
- [.github/workflows/ci.yaml](../.github/workflows/ci.yaml) (rustfmt and ESS disabled in test job)
- [Dockerfile](../Dockerfile) (Tchap-specific build steps)

### 13. Handler wiring and test state

Wires the `TchapConfig` into the handlers crate and the test state
infrastructure so that handlers can access Tchap configuration via axum
state extraction in both production and tests.

Files:
- [crates/handlers/src/lib.rs](../crates/handlers/src/lib.rs) (TchapConfig import)
- [crates/handlers/src/test_utils.rs](../crates/handlers/src/test_utils.rs) (TestState field + FromRef impl)

### 14. GraphQL user mutations

Disables the anonymous-user check in the `set_password_by_recovery` GraphQL
mutation so that authenticated users can use account recovery.

Files:
- [crates/handlers/src/graphql/mutations/user.rs](../crates/handlers/src/graphql/mutations/user.rs) (anonymous-user check disabled)

### 15. OIDC end session endpoint

Implements the OIDC `end_session_endpoint` so that clients can trigger user
logout via a redirect. The endpoint validates the `id_token_hint`, terminates
the OAuth2 and browser sessions, syncs devices with the homeserver, and
redirects to the `post_logout_redirect_uri`. The discovery endpoint exposes
the `end_session_endpoint` URL in its metadata.

Files:
- [crates/handlers/src/oauth2/end_session.rs](../crates/handlers/src/oauth2/end_session.rs) (endpoint handler + tests)
- [crates/handlers/src/oauth2/mod.rs](../crates/handlers/src/oauth2/mod.rs) (module registration)
- [crates/handlers/src/oauth2/discovery.rs](../crates/handlers/src/oauth2/discovery.rs) (end_session_endpoint in discovery metadata)
- [crates/router/src/endpoints.rs](../crates/router/src/endpoints.rs) (route definition)
- [crates/handlers/src/lib.rs](../crates/handlers/src/lib.rs) (route wiring)

### 16. Deactivated account recovery email

When a user requests a password reset but their account is deactivated
(`deactivated_at` is set), the recovery email job sends a specific
"account deactivated" email instead of the standard recovery email with a
reset link. No recovery ticket is created for deactivated accounts, so no
valid reset credential is emitted for them. The HTTP recovery flow is
unchanged (same "check your email" progress page).

Files:
- [crates/tasks/src/recovery.rs](../crates/tasks/src/recovery.rs) (deactivated-user branch in the recovery email job)
- [crates/tchap/src/recovery_email.rs](../crates/tchap/src/recovery_email.rs) (`send_deactivated_recovery_email` helper)
- [crates/templates/src/context.rs](../crates/templates/src/context.rs) (`EmailRecoveryDeactivatedContext`)
- [crates/templates/src/lib.rs](../crates/templates/src/lib.rs) (render function registration + export)
- [crates/email/src/mailer.rs](../crates/email/src/mailer.rs) (`send_recovery_deactivated_email`)
- [templates/emails/recovery_deactivated.html](../templates/emails/recovery_deactivated.html) (fallback HTML template)
- [templates/emails/recovery_deactivated.txt](../templates/emails/recovery_deactivated.txt) (fallback plain-text template)
- [templates/emails/recovery_deactivated.subject](../templates/emails/recovery_deactivated.subject) (fallback subject template)
- [tchap/resources/templates/emails/recovery_deactivated.html](../tchap/resources/templates/emails/recovery_deactivated.html) (Tchap-branded HTML template)
- [tchap/resources/templates/emails/recovery_deactivated.txt](../tchap/resources/templates/emails/recovery_deactivated.txt) (Tchap-branded plain-text template)
- [tchap/resources/templates/emails/recovery_deactivated.subject](../tchap/resources/templates/emails/recovery_deactivated.subject) (Tchap-branded subject template)

### 17. ProConnect-only registration

When the email from the OAuth2 `login_hint` belongs to a domain that matches regexp listed 
in the `register_proconnect_only_domains` policy data, the `register/proconnect_only`
policy entrypoint forces ProConnect on the registration page: the "continue
with email" button is hidden, and an explanatory block is shown above the
ProConnect button ("Se connecter avec ProConnect" title, the email address,
and the matched domain in a centered box).

Files:
- [policies/register/register_proconnect.rego](../policies/register/register_proconnect.rego) (`register/proconnect_only` policy entrypoint)
- [crates/policy/src/lib.rs](../crates/policy/src/lib.rs) (`evaluate_register_proconnect_only`)
- [crates/handlers/src/views/register/mod.rs](../crates/handlers/src/views/register/mod.rs) (policy evaluation, login hint passed to the template)
- [crates/templates/src/context.rs](../crates/templates/src/context.rs) (`RegisterContext.proconnect_only`, `RegisterContext.proconnect_login_hint`)
- [frontend/src/entrypoints/register.tsx](../frontend/src/entrypoints/register.tsx) (reads the ProConnect-only mount flag, switches to the providers-only form; the ProConnect-only notice reads the login hint from the prefilled email form field)
- [frontend/src/components/RegisterForm/RegisterForm.tsx](../frontend/src/components/RegisterForm/RegisterForm.tsx) (`ProconnectButton`, and `ProconnectOnlyNotice` — the explanatory block — rendered from the prefilled `email` form field)
- [frontend/locales/fr.json](../frontend/locales/fr.json) / [en.json](../frontend/locales/en.json) (`frontend.register.proconnect_only_description`)
- [tchap/resources/templates/pages/register/index.html](../tchap/resources/templates/pages/register/index.html) (mounts the register island with `data-proconnect-only`; the explanatory block itself is rendered by the island). **Gotcha (v1.31.0, minijinja 2.24)**: a bare `{{ proconnect_only }}` renders as `"True"` (Python-style bool), which the frontend's `=== "true"` check misses — the attribute must be rendered through `| tojson` to produce `"true"`.
- [tchap/resources/translations/fr.json](../tchap/resources/translations/fr.json) / [en.json](../tchap/resources/translations/en.json) (`mas.register.proconnect_only.*`, kept for the server-rendered pages)

### 18. Optional policy data reload kill switch

Upstream, the background task that reloads the OPA policy dynamic data every
minute cancels the shutdown token on a single transient database error, which
takes down the whole process. Under heavy load (e.g. an introspection-only
worker with a saturated connection pool), this turns a transient `PoolTimedOut`
into a restart loop. Setting the `MAS_TCHAP_DISABLE_POLICY_RELOAD` environment
variable skips the periodic reload entirely; the initial load at startup still
happens and fails loudly if the database is unavailable. Meant for workers that
never update dynamic policy data at runtime.

Files:
- [crates/cli/src/util.rs](../crates/cli/src/util.rs) (env-var gate in `load_policy_factory_dynamic_data_continuously`)

### 20. SSO email/displayname sync on login (feature-flagged)

When a user logs in via SSO with an already-linked account (same upstream
`sub`) and `tchap.update_sso_email_on_login` is enabled, the link handler
compares the subject and the email claims of the current upstream session
with the link row and the emails stored on the linked user. If the email
changed at the identity provider, the user's stored old emails are deleted and a `ProvisionUserJob` pushes the new email and the display
name (rendered from the new email via the provider's displayname template)
to the homeserver. The upstream link and the MXID are left unchanged, so no
new Matrix identity is created. An email already bound to another account is
never attached. The registration flow is untouched.

Files:
- [crates/handlers/src/upstream_oauth2/link.rs](../crates/handlers/src/upstream_oauth2/link.rs) (`sync_upstream_email_and_displayname` helper + call sites in the two link login arms + test)
- [crates/config/src/sections/tchap.rs](../crates/config/src/sections/tchap.rs) (`update_sso_email_on_login` option)
- [crates/data-model/src/tchap_config.rs](../crates/data-model/src/tchap_config.rs) (`TchapConfig.update_sso_email_on_login`)
- [crates/cli/src/commands/server.rs](../crates/cli/src/commands/server.rs) (config mapping, inside `:tchap:` block)
- [crates/tchap/src/test_utils.rs](../crates/tchap/src/test_utils.rs) (test config)
- [tchap/conf/config.yaml.j2](../tchap/conf/config.yaml.j2) (`update_sso_email_on_login` deployment flag)
### 19. ProConnect-only login (password gating by email domain)

Mirrors feature #17 for the login flow: when the email domain of the
`login_hint` (login page) or of the submitted email (password recovery) matches
a regexp listed in the `login_proconnect_only_domains` policy data, the
`login/proconnect_only` policy entrypoint forces ProConnect and password-based
authentication is refused:

- `GET /login`: the username/password fields, the submit button, the "forgot
  password" link and the form separator are hidden, and an explanatory notice
  is shown above the ProConnect button (email address + matched domain in a
  centered box).

The data lives in a **separate key** from the registration one
(`login_proconnect_only_domains` vs `register_proconnect_only_domains`) so both
gates can be rolled out domain by domain, independently. Regexes are matched
**unanchored** by OPA's `regex.match` against the lowercased email domain.

Data is managed via the admin API (`POST /api/admin/v1/policy-data`, hot
reloaded through the `ArcSwap` + 1-minute DB poll) or as a startup default in
the YAML `policy.data` section; absence of the key defaults to no gating.

Files:
- [policies/login/login_proconnect.rego](../policies/login/login_proconnect.rego) (`login/proconnect_only` policy entrypoint)
- [policies/login/login_proconnect_test.rego](../policies/login/login_proconnect_test.rego) (OPA tests)
- [policies/Makefile](../policies/Makefile) (Tchap inputs + entrypoints)
- [crates/policy/src/lib.rs](../crates/policy/src/lib.rs) (`evaluate_login_proconnect_only`)
- [crates/cli/src/util.rs](../crates/cli/src/util.rs) / [crates/handlers/src/test_utils.rs](../crates/handlers/src/test_utils.rs) (entrypoint wiring)
- [crates/handlers/src/views/login.rs](../crates/handlers/src/views/login.rs) (GET evaluation)
- [crates/tchap/src/lib.rs](../crates/tchap/src/lib.rs) (`proconnect_only_login_message`, `proconnect_only_recovery_message`)
- [crates/templates/src/context.rs](../crates/templates/src/context.rs) (`LoginContext.proconnect_only`, `LoginContext.proconnect_login_hint`)
- [tchap/resources/templates/pages/login.html](../tchap/resources/templates/pages/login.html) (hidden password form + notice)
- [tchap/resources/translations/{fr,en}.json](../tchap/resources/translations/fr.json) (`mas.login.proconnect_only.description`)

Note: `tchap/pre-commit-check.sh` does **not** rebuild the OPA WASM bundle;
run `make -C policies DOCKER=1 policy.wasm test lint` after any `.rego` change
before running `cargo test` (the WASM is gitignored, and
`PolicyFactory::load` fails with `MissingEntrypoint` if the bundle is stale).

## Excluded files (Tchap-only, no upstream counterpart)

These files exist only in the Tchap fork and have no upstream equivalent:
- `crates/tchap/**` — the Tchap crate
- `crates/handlers/src/oauth2/end_session.rs` — Tchap-only end session handler
- `frontend/tchap/**` — Tchap frontend components
- `templates/emails/recovery_deactivated.{html,txt,subject}` — deactivated-account recovery email fallback templates
- `tchap/resources/templates/emails/recovery_deactivated.{html,txt,subject}` — deactivated-account recovery email branded templates
- `tchap/resources/**` — Tchap templates, emails, and resources
- `tchap/start*.sh`, `tchap/docker-compose.yml`, `tchap/build*.sh` — Tchap dev tooling
- `.github/workflows/build_tchap.yaml` — Tchap CI workflow (disabled backup)

## Upstream merge procedure

When merging a new upstream tag:

1. Read this file to understand which features touch which files.
2. For each conflict, check if the file has `:tchap:` tags.
3. Preserve all `:tchap:` tagged code.
4. Accept the upstream version for non-tagged conflicts.
5. Adapt `:tchap:` code if the upstream API has changed.
6. Update the `tag:` line at the top of this file.
7. Run `cargo check --workspace` and fix any compilation errors.
8. Prefix all commit messages with `:tchap:` (e.g. `:tchap: fix merge conflict
   for v1.25.1`).
