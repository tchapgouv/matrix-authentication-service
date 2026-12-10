// Copyright 2025, 2026 Element Creations Ltd.
// Copyright 2024, 2025 New Vector Ltd.
// Copyright 2022-2024 The Matrix.org Foundation C.I.C.
//
// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Element-Commercial
// Please see LICENSE files in the repository root for full details.

use std::{
    net::IpAddr,
    sync::{Arc, LazyLock},
};

use axum::{
    Form,
    extract::{Path, State},
    response::{Html, IntoResponse, Response},
};
use axum_extra::typed_header::TypedHeader;
use hyper::StatusCode;
use mas_axum_utils::{
    GenericError, RecordAsRequester, SessionInfoExt,
    cookies::CookieJar,
    csrf::{CsrfExt, ProtectedForm},
    record_error,
};
use mas_data_model::{
    BoxClock, BoxRng, TchapConfig, UpstreamOAuthAuthorizationSession,
    UpstreamOAuthProviderOnConflict, UserRegistration,
};
use mas_jose::jwt::Jwt;
use mas_matrix::HomeserverConnection;
use mas_policy::Policy;
use mas_router::UrlBuilder;
use mas_storage::{
    BoxRepository, Pagination, RepositoryAccess,
    queue::{ProvisionUserJob, QueueJobRepositoryExt as _},
    upstream_oauth2::{
        UpstreamOAuthLinkFilter, UpstreamOAuthLinkRepository, UpstreamOAuthSessionRepository,
    },
    user::{BrowserSessionRepository, UserEmailRepository, UserRepository},
};
use mas_templates::{
    ErrorContext, FieldError, FormError, TemplateContext, Templates, ToFormState,
    UpstreamExistingLinkContext, UpstreamRegister, UpstreamSuggestLink,
};
use minijinja::Environment;
use opentelemetry::{Key, KeyValue, metrics::Counter};
use serde::{Deserialize, Serialize};
//:tchap:
use tchap::{self, EmailAllowedResult};
//:tchap: end
use thiserror::Error;
use ulid::Ulid;

use super::{
    UpstreamSessionsCookie,
    template::{AttributeMappingContext, environment},
};
use crate::{
    BoundActivityTracker, METER, PreferredLanguage, SiteConfig, impl_from_error_for_route,
    session::render_account_inactive,
    views::{register::UserRegistrationSessionsCookie, shared::OptionalPostAuthAction},
};

static LOGIN_COUNTER: LazyLock<Counter<u64>> = LazyLock::new(|| {
    METER
        .u64_counter("mas.upstream_oauth2.login")
        .with_description("Successful upstream OAuth 2.0 login to existing accounts")
        .with_unit("{login}")
        .build()
});
static REGISTRATION_COUNTER: LazyLock<Counter<u64>> = LazyLock::new(|| {
    METER
        .u64_counter("mas.upstream_oauth2.registration")
        .with_description("Successful upstream OAuth 2.0 registration")
        .with_unit("{registration}")
        .build()
});
const PROVIDER: Key = Key::from_static_str("provider");

const DEFAULT_LOCALPART_TEMPLATE: &str = "{{ user.preferred_username }}";
const DEFAULT_DISPLAYNAME_TEMPLATE: &str = "{{ user.name }}";
const DEFAULT_EMAIL_TEMPLATE: &str = "{{ user.email }}";

#[derive(Debug, Error)]
pub(crate) enum RouteError {
    /// Couldn't find the link specified in the URL
    #[error("Link not found")]
    LinkNotFound,

    /// Couldn't find the session on the link
    #[error("Session {0} not found")]
    SessionNotFound(Ulid),

    /// Couldn't find the user
    #[error("User {0} not found")]
    UserNotFound(Ulid),

    /// Couldn't find upstream provider
    #[error("Upstream provider {0} not found")]
    ProviderNotFound(Ulid),

    /// Required attribute rendered to an empty string
    #[error("Template {template:?} rendered to an empty string")]
    RequiredAttributeEmpty { template: String },

    /// Required claim was missing in `id_token`
    #[error(
        "Template {template:?} could not be rendered from the upstream provider's response for required claim"
    )]
    RequiredAttributeRender {
        template: String,

        #[source]
        source: minijinja::Error,
    },

    /// Session was already consumed
    #[error("Session {0} already consumed")]
    SessionConsumed(Ulid),

    #[error("Missing session cookie")]
    MissingCookie,

    #[error("Invalid form action")]
    InvalidFormAction,

    #[error("Homeserver connection error")]
    HomeserverConnection(#[source] anyhow::Error),

    #[error(transparent)]
    Internal(Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl_from_error_for_route!(mas_templates::TemplateError);
impl_from_error_for_route!(mas_axum_utils::csrf::CsrfError);
impl_from_error_for_route!(super::cookie::UpstreamSessionNotFound);
impl_from_error_for_route!(mas_storage::RepositoryError);
impl_from_error_for_route!(mas_policy::EvaluationError);
impl_from_error_for_route!(mas_jose::jwt::JwtDecodeError);
impl_from_error_for_route!(crate::session::SessionLoadError);

impl IntoResponse for RouteError {
    fn into_response(self) -> axum::response::Response {
        let sentry_event_id = record_error!(
            self,
            Self::Internal(_)
                | Self::RequiredAttributeEmpty { .. }
                | Self::RequiredAttributeRender { .. }
                | Self::SessionNotFound(_)
                | Self::ProviderNotFound(_)
                | Self::UserNotFound(_)
                | Self::HomeserverConnection(_)
        );

        let status_code = match self {
            Self::LinkNotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };

        let response = GenericError::new(status_code, self);
        (sentry_event_id, response).into_response()
    }
}

/// Utility function to render an attribute template.
///
/// # Parameters
///
/// * `environment` - The minijinja environment to use to render the template
/// * `template` - The template to use to render the claim
/// * `required` - Whether the attribute is required or not
///
/// # Errors
///
/// Returns an error if the attribute is required but fails to render or is
/// empty
fn render_attribute_template(
    environment: &Environment,
    template: &str,
    context: &minijinja::Value,
    required: bool,
) -> Result<Option<String>, RouteError> {
    match environment.render_str(template, context) {
        Ok(value) if value.is_empty() => {
            if required {
                return Err(RouteError::RequiredAttributeEmpty {
                    template: template.to_owned(),
                });
            }

            Ok(None)
        }

        Ok(value) => Ok(Some(value)),

        Err(source) => {
            if required {
                return Err(RouteError::RequiredAttributeRender {
                    template: template.to_owned(),
                    source,
                });
            }

            tracing::warn!(error = &source as &dyn std::error::Error, %template, "Error while rendering template");
            Ok(None)
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase", tag = "action")]
pub(crate) enum FormData {
    Register {
        #[serde(default)]
        username: Option<String>,
        #[serde(default)]
        import_email: Option<String>,
        #[serde(default)]
        import_display_name: Option<String>,
        #[serde(default)]
        accept_terms: Option<String>,
    },
    Link,
}

impl ToFormState for FormData {
    type Field = mas_templates::UpstreamRegisterFormField;
}

#[tracing::instrument(
    name = "handlers.upstream_oauth2.link.get",
    fields(upstream_oauth_link.id = %link_id),
    skip_all,
)]
pub(crate) async fn get(
    mut rng: BoxRng,
    clock: BoxClock,
    mut repo: BoxRepository,
    mut policy: Policy,
    PreferredLanguage(locale): PreferredLanguage,
    State(templates): State<Templates>,
    State(url_builder): State<UrlBuilder>,
    State(homeserver): State<Arc<dyn HomeserverConnection>>,
    //:tchap:
    State(tchap_config): State<TchapConfig>,
    //:tchap:end
    cookie_jar: CookieJar,
    activity_tracker: BoundActivityTracker,
    user_agent: Option<TypedHeader<headers::UserAgent>>,
    Path(link_id): Path<Ulid>,
) -> Result<impl IntoResponse, RouteError> {
    let user_agent = user_agent.map(|ua| ua.as_str().to_owned());
    let sessions_cookie = UpstreamSessionsCookie::load(&cookie_jar);
    let (session_id, post_auth_action, username) = sessions_cookie
        .lookup_link(link_id)
        .map_err(|_| RouteError::MissingCookie)?;

    // Owned copy of the username the user typed on the registration page before
    // starting the flow, if any, so we can consume the cookie later.
    let carried_username = username.map(ToOwned::to_owned);

    let link = repo
        .upstream_oauth_link()
        .lookup(link_id)
        .await?
        .ok_or(RouteError::LinkNotFound)?;

    let upstream_session = repo
        .upstream_oauth_session()
        .lookup(session_id)
        .await?
        .ok_or(RouteError::SessionNotFound(session_id))?;

    // This checks that we're in a browser session which is allowed to consume this
    // link: the upstream auth session should have been started in this browser.
    if upstream_session.link_id() != Some(link.id) {
        return Err(RouteError::SessionNotFound(session_id));
    }

    if upstream_session.is_consumed() {
        return Err(RouteError::SessionConsumed(session_id));
    }

    let (user_session_info, cookie_jar) = cookie_jar.session_info();
    let (csrf_token, mut cookie_jar) = cookie_jar.csrf_token(&clock, &mut rng);
    let maybe_user_session = user_session_info.load_active_session(&mut repo).await?;

    let response = match (maybe_user_session, link.user_id) {
        (Some(session), Some(user_id)) if session.user.id == user_id => {
            // Session already linked, and link matches the currently logged
            // user. Mark the session as consumed and renew the authentication.
            //:tchap:
            if tchap_config.update_sso_email_on_login {
                sync_upstream_email_and_displayname(
                    &mut rng,
                    &clock,
                    &mut repo,
                    &session.user,
                    &upstream_session,
                    &link,
                )
                .await?;
            }
            //:tchap: end
            let upstream_session = repo
                .upstream_oauth_session()
                .consume(&clock, upstream_session, &session)
                .await?;

            repo.browser_session()
                .authenticate_with_upstream(&mut rng, &clock, &session, &upstream_session)
                .await?;

            cookie_jar = cookie_jar.set_session(&session);

            repo.save().await?;

            let post_auth_action = OptionalPostAuthAction {
                post_auth_action: post_auth_action.cloned(),
            };

            post_auth_action.go_next(&url_builder).into_response()
        }

        (Some(user_session), Some(user_id)) => {
            // Session already linked, but link doesn't match the currently
            // logged user. Suggest logging out of the current user
            // and logging in with the new one
            let user = repo
                .user()
                .lookup(user_id)
                .await?
                .ok_or(RouteError::UserNotFound(user_id))?;

            let ctx = UpstreamExistingLinkContext::new(user)
                .with_session(user_session)
                .with_csrf(csrf_token.form_value())
                .with_language(locale);

            Html(templates.render_upstream_oauth2_link_mismatch(&ctx)?).into_response()
        }

        (Some(user_session), None) => {
            // Session not linked, but user logged in: suggest linking account
            let ctx = UpstreamSuggestLink::new(&link)
                .with_session(user_session)
                .with_csrf(csrf_token.form_value())
                .with_language(locale);

            Html(templates.render_upstream_oauth2_suggest_link(&ctx)?).into_response()
        }

        (None, Some(user_id)) => {
            // Session linked, but user not logged in: do the login
            let mut user = repo
                .user()
                .lookup(user_id)
                .await?
                .ok_or(RouteError::UserNotFound(user_id))?;

            //:tchap:
            //reactivate user if deactivated
            if user.deactivated_at.is_some() {
                homeserver
                    .reactivate_user(&user.username)
                    .await
                    .map_err(|err| {
                        tracing::error!(
                            user.id = %user.id,
                            "Failed to reactivate user on homeserver, aborting reactivation"
                        );
                        RouteError::HomeserverConnection(err)
                    })?;

                user = repo.user().reactivate(user).await?;

                let env = environment();
                let provider = repo
                    .upstream_oauth_provider()
                    .lookup(link.provider_id)
                    .await?
                    .ok_or(RouteError::ProviderNotFound(link.provider_id))?;

                let maybe_email =
                    extract_email_from_oauth_session(&env, &upstream_session, &provider)?;

                if let Some(email) = maybe_email {
                    let existing_email = repo.user_email().find(&user, &email).await?;
                    if existing_email.is_none() {
                        tracing::info!(
                            user.id = %user.id,
                            "Restoring email in a previously deactivated account"
                        );
                        repo.user_email()
                            .add(&mut rng, &clock, &user, email)
                            .await?;

                        let job = ProvisionUserJob::new(&user);
                        repo.queue_job().schedule_job(&mut rng, &clock, job).await?;
                    }
                }
            }
            /*
            // Check that the user is not locked or deactivated. Preserve the
            // stashed post-auth action (the ultimate grant/device/compat
            // destination) so the interstitial's sign-in button resumes it,
            // rather than re-entering the upstream link flow.
            if user.deactivated_at.is_some() || user.locked_at.is_some() {
                let (cookie_jar, response) = render_account_inactive(
                    &templates,
                    &locale,
                    &clock,
                    &mut rng,
                    cookie_jar,
                    user,
                    post_auth_action.cloned(),
                )?;
                return Ok((cookie_jar, response));
            */

            if user.locked_at.is_some() {
                let (cookie_jar, response) = render_account_inactive(
                    &templates,
                    &locale,
                    &clock,
                    &mut rng,
                    cookie_jar,
                    user,
                    post_auth_action.cloned(),
                )?;
                return Ok((cookie_jar, response));
                //:tchap:end
            }

            //:tchap:
            if tchap_config.update_sso_email_on_login {
                sync_upstream_email_and_displayname(
                    &mut rng,
                    &clock,
                    &mut repo,
                    &user,
                    &upstream_session,
                    &link,
                )
                .await?;
            }
            //:tchap: end

            let session = repo
                .browser_session()
                .add(&mut rng, &clock, &user, user_agent)
                .await?;

            // Attribute this request (and its log line) to the user being
            // logged in through the upstream provider.
            user.maybe_record_as_requester();

            let upstream_session = repo
                .upstream_oauth_session()
                .consume(&clock, upstream_session, &session)
                .await?;

            repo.browser_session()
                .authenticate_with_upstream(&mut rng, &clock, &session, &upstream_session)
                .await?;

            let post_auth_action = OptionalPostAuthAction {
                post_auth_action: post_auth_action.cloned(),
            };

            cookie_jar = sessions_cookie
                .consume_link(link_id)?
                .save(cookie_jar, &clock);
            cookie_jar = cookie_jar.set_session(&session);

            repo.save().await?;

            LOGIN_COUNTER.add(
                1,
                &[KeyValue::new(
                    PROVIDER,
                    upstream_session.provider_id.to_string(),
                )],
            );

            post_auth_action.go_next(&url_builder).into_response()
        }

        (None, None) => {
            // Session not linked and used not logged in: suggest creating an
            // account or logging in an existing user
            let id_token = upstream_session.id_token().map(Jwt::try_from).transpose()?;

            let provider = repo
                .upstream_oauth_provider()
                .lookup(link.provider_id)
                .await?
                .ok_or(RouteError::ProviderNotFound(link.provider_id))?;

            let env = environment();

            let mut context = AttributeMappingContext::new();
            if let Some(id_token) = id_token {
                let (_, payload) = id_token.into_parts();
                context = context.with_id_token_claims(payload);
            }
            if let Some(extra_callback_parameters) = upstream_session.extra_callback_parameters() {
                context = context.with_extra_callback_parameters(extra_callback_parameters.clone());
            }
            if let Some(userinfo) = upstream_session.userinfo() {
                context = context.with_userinfo_claims(userinfo.clone());
            }
            let context = context.build();

            let displayname = if provider.claims_imports.displayname.ignore() {
                None
            } else {
                let template = provider
                    .claims_imports
                    .displayname
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_DISPLAYNAME_TEMPLATE);

                render_attribute_template(
                    &env,
                    template,
                    &context,
                    provider.claims_imports.displayname.is_required(),
                )?
            };

            let email = if provider.claims_imports.email.ignore() {
                None
            } else {
                let template = provider
                    .claims_imports
                    .email
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_EMAIL_TEMPLATE);

                render_attribute_template(
                    &env,
                    template,
                    &context,
                    provider.claims_imports.email.is_required(),
                )?
            };

            let forced_or_required = provider.claims_imports.localpart.is_forced_or_required();

            let carried_username = if forced_or_required {
                // The provider picks the localpart, not the user
                None
            } else {
                carried_username
            };

            // We do a bunch of checks for the localpart. Instead of using nested ifs all
            // the way, we use a labelled block, and use `break` for 'exiting' early when
            // needed
            let localpart = 'localpart: {
                let localpart = if let Some(username) = carried_username {
                    username
                } else if provider.claims_imports.localpart.ignore() {
                    break 'localpart None;
                } else {
                    let template = provider
                        .claims_imports
                        .localpart
                        .template
                        .as_deref()
                        .unwrap_or(DEFAULT_LOCALPART_TEMPLATE);

                    let Some(localpart) = render_attribute_template(
                        &env,
                        template,
                        &context,
                        provider.claims_imports.localpart.is_required(),
                    )?
                    else {
                        break 'localpart None;
                    };

                    localpart
                };

                //:tchap:
                // matching is done by email so we search users by email and not username

                // We got a localpart candidate. We need to check if it's
                // available, and if it's not apply the conflict resolution setup in
                // the config

                let template = provider
                    .claims_imports
                    .email
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_EMAIL_TEMPLATE);

                let maybe_email = render_attribute_template(
                    &env,
                    template,
                    &context,
                    provider.claims_imports.email.is_required(),
                )?;

                //let maybe_existing_user = repo.user().find_by_username(&localpart).await?;

                //search user by email first
                let oidc_email = maybe_email.unwrap();
                let mut maybe_existing_user =
                    tchap::search_user_by_email(&mut repo, &oidc_email, &tchap_config).await?;

                // if user was not found by email, search by username
                if maybe_existing_user.is_none() {
                    maybe_existing_user = repo.user().find_by_username(&localpart).await?;

                    if let Some(existing_user) = &maybe_existing_user {
                        let email = &repo
                            .user_email()
                            .all(existing_user)
                            .await?
                            .first()
                            .map(|user_email| user_email.email.clone());

                        if email.is_some() {
                            let message = format!("Un compte Tchap existe avec username:{localpart} avec email:{email}. L'email diffère de votre email Proconnect:{oidc_email}. 
                                    Veuillez contacter le support Tchap: support@tchap.beta.gouv.fr", email=email.as_ref().unwrap());

                            tracing::warn!(
                                upstream_oauth_provider.id = %provider.id,
                                upstream_oauth_link.id = %link.id,
                                user.id = %existing_user.id,
                                message);

                            //if email is not None, there is a conflict between the username and
                            // the email we know and the ones from proconnect
                            let ctx = ErrorContext::new()
                                .with_code("invalid_data")
                                .with_description(message)
                                .with_language(&locale);

                            return Ok((
                                cookie_jar,
                                Html(templates.render_error(&ctx)?).into_response(),
                            ));
                        }
                    }
                }
                //:tchap: end

                if let Some(mut existing_user) = maybe_existing_user {
                    if !forced_or_required {
                        tracing::warn!(
                            upstream_oauth_provider.id = %provider.id,
                            upstream_oauth_link.id = %link.id,
                            user.id = %existing_user.id,
                            "Localpart {localpart:?} is already used by another user. As the username is just a suggestion, it was ignored."
                        );
                        break 'localpart None;
                    }

                    match provider.claims_imports.localpart.on_conflict {
                        // We matched an existing user, but the server doesn't allow us to link to
                        // existing users automatically. In this case, we error out
                        UpstreamOAuthProviderOnConflict::Fail => {
                            tracing::warn!(
                                upstream_oauth_provider.id = %provider.id,
                                upstream_oauth_link.id = %link.id,
                                user.id = %existing_user.id,
                                "Upstream provider returned a localpart {localpart:?} which is already used by another user. Configuration doesn't allow for automatic linking of existing users."
                            );

                            // TODO: translate
                            let ctx = ErrorContext::new()
                                .with_code("User exists")
                                .with_description(format!(
                                    r"Upstream account provider returned {localpart:?} as username,
                                    which is not linked to that upstream account. Your homeserver does not allow
                                    linking an upstream account to an existing account"
                                ))
                                .with_language(&locale);

                            return Ok((
                                cookie_jar,
                                Html(templates.render_error(&ctx)?).into_response(),
                            ));
                        }

                        // We matched an existing user and the conflict resolution is to add the
                        // link to the existing user. In this case, we add the link
                        UpstreamOAuthProviderOnConflict::Add => {
                            tracing::info!(
                                user.id = %existing_user.id,
                                upstream_oauth_provider.id = %provider.id,
                                upstream_oauth_link.id = %link.id,
                                upstream_oauth_link.subject = link.subject,
                                "Upstream account mapped localpart {localpart:?} matched an existing user, linking"
                            );

                            // Add link to the user
                            repo.upstream_oauth_link()
                                .associate_to_user(&link, &existing_user)
                                .await?;
                        }

                        // We matched an existing user and the conflict resolution is to replace any
                        // link on the existing user with this one
                        UpstreamOAuthProviderOnConflict::Replace => {
                            // Find existing links for this provider and user
                            let filter = UpstreamOAuthLinkFilter::new()
                                .for_provider(&provider)
                                .for_user(&existing_user);
                            let mut cursor = Pagination::first(100);
                            let mut removed = 0;
                            loop {
                                let page = repo.upstream_oauth_link().list(filter, cursor).await?;
                                for edge in page.edges {
                                    // Remove any existing links for this provider and user
                                    repo.upstream_oauth_link().remove(&clock, edge.node).await?;
                                    cursor = cursor.after(edge.cursor);
                                    removed += 1;
                                }

                                if !page.has_next_page {
                                    break;
                                }
                            }

                            if removed > 0 {
                                tracing::warn!(
                                    user.id = %existing_user.id,
                                    upstream_oauth_provider.id = %provider.id,
                                    upstream_oauth_link.id = %link.id,
                                    upstream_oauth_link.subject = link.subject,
                                    "Upstream account mapped localpart {localpart:?} matched an existing user, replaced {removed} links"
                                );
                            } else {
                                tracing::info!(
                                    user.id = %existing_user.id,
                                    upstream_oauth_provider.id = %provider.id,
                                    upstream_oauth_link.id = %link.id,
                                    upstream_oauth_link.subject = link.subject,
                                    "Upstream account mapped localpart {localpart:?} matched an existing user, linking"
                                );
                            }

                            // Add link to the user
                            repo.upstream_oauth_link()
                                .associate_to_user(&link, &existing_user)
                                .await?;
                        }

                        // We matched an existing user and the conflict resolution is to link to the
                        // existing user *only if* there is no existing link on that user
                        UpstreamOAuthProviderOnConflict::Set => {
                            // Find existing links for this provider and user
                            let filter = UpstreamOAuthLinkFilter::new()
                                .for_provider(&provider)
                                .for_user(&existing_user);

                            let count = repo.upstream_oauth_link().count(filter).await?;
                            if count > 0 {
                                tracing::warn!(
                                    upstream_oauth_provider.id = %provider.id,
                                    upstream_oauth_link.id = %link.id,
                                    user.id = %existing_user.id,
                                    "Upstream provider returned a localpart {localpart:?} matching an existing user who already has {count} link(s) to this provider, which isn't allowed by the conflict resolution"
                                );

                                // TODO: translate
                                let ctx = ErrorContext::new()
                                    .with_code("User exists")
                                    .with_description(format!(
                                        r"Upstream account provider returned {localpart:?} as username,
                                        but this user already has an existing link to this provider.
                                        Your homeserver does not allow replacing upstream account links automatically."
                                    ))
                                    .with_language(&locale);

                                return Ok((
                                    cookie_jar,
                                    Html(templates.render_error(&ctx)?).into_response(),
                                ));
                            }

                            // Add link to the user
                            repo.upstream_oauth_link()
                                .associate_to_user(&link, &existing_user)
                                .await?;
                        }
                    }

                    // Now that we've resolved the conflict, log in that existing user

                    //:tchap:
                    // we want to reactivate the account
                    // we want to set the email because it might have been deleted when deactivating
                    if existing_user.deactivated_at.is_some() {
                        tracing::info!(
                            user.id = %existing_user.id,
                            "Existing account was deactivated, reactivate it"
                        );

                        // Call the homeserver synchronously to reactivate the user
                        let _ = homeserver.reactivate_user(&existing_user.username).await;

                        // Now reactivate the user in our database
                        existing_user = repo.user().reactivate(existing_user).await?;

                        // Add email if not existing
                        let existing_email =
                            repo.user_email().find(&existing_user, &oidc_email).await?;
                        if existing_email.is_none() {
                            tracing::info!(
                                user.id = %existing_user.id,
                                "Restore email in a previously deactivated account"
                            );
                            repo.user_email()
                                .add(&mut rng, &clock, &existing_user, oidc_email)
                                .await?;

                            let job = ProvisionUserJob::new(&existing_user);
                            repo.queue_job().schedule_job(&mut rng, &clock, job).await?;
                        }
                    }
                    /*
                    // Check that the user is not locked or deactivated, preserving
                    // the stashed post-auth action so the interstitial resumes it.
                    if existing_user.deactivated_at.is_some() || existing_user.locked_at.is_some() {
                        let (cookie_jar, response) = render_account_inactive(
                            &templates,
                            &locale,
                            &clock,
                            &mut rng,
                            cookie_jar,
                            existing_user,
                            post_auth_action.cloned(),
                        )?;
                        return Ok((cookie_jar, response));
                    :tchap: end
                    */

                    if existing_user.locked_at.is_some() {
                        let (cookie_jar, response) = render_account_inactive(
                            &templates,
                            &locale,
                            &clock,
                            &mut rng,
                            cookie_jar,
                            existing_user,
                            post_auth_action.cloned(),
                        )?;
                        return Ok((cookie_jar, response));
                    }

                    let session = repo
                        .browser_session()
                        .add(&mut rng, &clock, &existing_user, user_agent)
                        .await?;

                    // Attribute this request (and its log line) to the user
                    // being logged in through the upstream provider.
                    existing_user.maybe_record_as_requester();

                    let upstream_session = repo
                        .upstream_oauth_session()
                        .consume(&clock, upstream_session, &session)
                        .await?;

                    repo.browser_session()
                        .authenticate_with_upstream(&mut rng, &clock, &session, &upstream_session)
                        .await?;

                    let post_auth_action = OptionalPostAuthAction {
                        post_auth_action: post_auth_action.cloned(),
                    };

                    let cookie_jar = sessions_cookie
                        .consume_link(link_id)?
                        .save(cookie_jar, &clock)
                        .set_session(&session);

                    repo.save().await?;

                    // Count this 'on-the-fly' linking as a login
                    LOGIN_COUNTER.add(
                        1,
                        &[KeyValue::new(
                            PROVIDER,
                            upstream_session.provider_id.to_string(),
                        )],
                    );

                    return Ok((
                        cookie_jar,
                        post_auth_action.go_next(&url_builder).into_response(),
                    ));
                }

                // when user is not found, verify that the email is allowed on the server for
                // account creation
                //:tchap:
                let template = provider
                    .claims_imports
                    .email
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_EMAIL_TEMPLATE);

                let email = render_attribute_template(
                    &env,
                    template,
                    &context,
                    provider.claims_imports.email.is_required(),
                )?;

                if let Some(error_ctx) = validate_email_for_server(
                    //:tchap: borrow instead of unwrapping: the email is used
                    // again below in the policy evaluation
                    email.as_deref().unwrap(),
                    &homeserver,
                    &tchap_config,
                    &locale,
                    //:tchap: enrich the message with the client login_hint
                    tchap::login_hint_from_post_auth_action(&mut repo, post_auth_action)
                        .await?
                        .as_deref(),
                )
                .await?
                {
                    return Ok((
                        cookie_jar,
                        Html(templates.render_error(&error_ctx)?).into_response(),
                    ));
                }
                //:tchap: end

                // We've got a localpart from the template. Let's run the policy
                // engine on this registration and react early to a problem on
                // the username
                let res = policy
                    .evaluate_register(mas_policy::RegisterInput {
                        registration_method: mas_policy::RegistrationMethod::UpstreamOAuth2,
                        username: &localpart,
                        email: email.as_deref(),
                        requester: mas_policy::Requester {
                            ip_address: activity_tracker.ip(),
                            user_agent: user_agent.clone(),
                        },
                    })
                    .await?;

                // We don't do a full policy check at this point, only look for violations on
                // the username
                if res
                    .violations
                    .iter()
                    .any(|violation| violation.field.as_deref() == Some("username"))
                {
                    if !forced_or_required {
                        tracing::warn!(
                            upstream_oauth_provider.id = %provider.id,
                            upstream_oauth_link.id = %link.id,
                            "Localpart {localpart:?} was denied by the policy ({res}). As the username is just a suggestion, it was ignored."
                        );
                        break 'localpart None;
                    }

                    // If the username policy check fails, we display an error message.
                    // TODO: translate
                    let ctx = ErrorContext::new()
                        .with_code("Policy error")
                        .with_description(format!(
                            r"Upstream account provider returned {localpart:?} as username,
                            which does not pass the policy check: {res}"
                        ))
                        .with_language(&locale);

                    return Ok((
                        cookie_jar,
                        Html(templates.render_error(&ctx)?).into_response(),
                    ));
                }

                // Now let's check if the localpart is allowed by the homeserver. It's possible
                // that it's plain invalid (although that should have been caught by the
                // policy), or just reserved by an application service
                let is_available = homeserver
                    .is_localpart_available(&localpart)
                    .await
                    .map_err(RouteError::HomeserverConnection)?;

                if !is_available {
                    if !forced_or_required {
                        tracing::warn!(
                            upstream_oauth_provider.id = %provider.id,
                            upstream_oauth_link.id = %link.id,
                            "Localpart {localpart:?} isn't available on the homeserver. As the username is just a suggestion, it was ignored."
                        );
                        break 'localpart None;
                    }

                    // TODO: translate
                    let ctx = ErrorContext::new()
                        .with_code("Localpart not available")
                        .with_description(format!(
                            r"Localpart {localpart:?} is not available on this homeserver"
                        ))
                        .with_language(&locale);

                    return Ok((
                        cookie_jar,
                        Html(templates.render_error(&ctx)?).into_response(),
                    ));
                }

                Some(localpart)
            };

            if provider.claims_imports.skip_confirmation {
                let Some(localpart) = localpart else {
                    return Err(RouteError::Internal(
                        "No localpart available even though the provider is configured to skip confirmation, this is a bug!".into()
                    ));
                };

                // Register on the fly
                REGISTRATION_COUNTER.add(1, &[KeyValue::new(PROVIDER, provider.id.to_string())]);

                let registration = prepare_user_registration(
                    &mut rng,
                    &clock,
                    &mut repo,
                    upstream_session,
                    localpart,
                    displayname,
                    email,
                    activity_tracker.ip(),
                    user_agent,
                    post_auth_action.map(|action| serde_json::json!(action)),
                )
                .await?;

                let registrations = UserRegistrationSessionsCookie::load(&cookie_jar);

                let cookie_jar = sessions_cookie
                    .consume_link(link_id)?
                    .save(cookie_jar, &clock);

                let cookie_jar = registrations.add(&registration).save(cookie_jar, &clock);

                repo.save().await?;

                // Redirect to the user registration flow, in case we have any other step to
                // finish
                return Ok((
                    cookie_jar,
                    url_builder
                        .redirect(&mas_router::RegisterFinish::new(registration.id))
                        .into_response(),
                ));
            }

            // Else we show the upstream registration screen
            let mut ctx = UpstreamRegister::new(link.clone(), provider.clone());

            if let Some(localpart) = localpart {
                ctx = ctx.with_localpart(
                    localpart,
                    provider.claims_imports.localpart.is_forced_or_required(),
                );
            }

            if let Some(displayname) = displayname {
                ctx = ctx.with_display_name(
                    displayname,
                    provider.claims_imports.displayname.is_forced_or_required(),
                );
            }

            if let Some(email) = email {
                ctx = ctx.with_email(email, provider.claims_imports.email.is_forced_or_required());
            }

            let ctx = ctx.with_csrf(csrf_token.form_value()).with_language(locale);

            Html(templates.render_upstream_oauth2_do_register(&ctx)?).into_response()
        }
    };

    Ok((cookie_jar, response))
}

#[tracing::instrument(
    name = "handlers.upstream_oauth2.link.post",
    fields(upstream_oauth_link.id = %link_id),
    skip_all,
)]
pub(crate) async fn post(
    mut rng: BoxRng,
    clock: BoxClock,
    mut repo: BoxRepository,
    cookie_jar: CookieJar,
    user_agent: Option<TypedHeader<headers::UserAgent>>,
    mut policy: Policy,
    PreferredLanguage(locale): PreferredLanguage,
    activity_tracker: BoundActivityTracker,
    State(templates): State<Templates>,
    State(homeserver): State<Arc<dyn HomeserverConnection>>,
    State(url_builder): State<UrlBuilder>,
    State(site_config): State<SiteConfig>,
    Path(link_id): Path<Ulid>,
    Form(form): Form<ProtectedForm<FormData>>,
) -> Result<Response, RouteError> {
    let user_agent = user_agent.map(|ua| ua.as_str().to_owned());
    let form = cookie_jar.verify_form(&clock, form)?;

    let sessions_cookie = UpstreamSessionsCookie::load(&cookie_jar);
    // The carried username doesn't matter here: the username the user picked,
    // if they were allowed to pick one, comes from the form
    let (session_id, post_auth_action, _username) = sessions_cookie
        .lookup_link(link_id)
        .map_err(|_| RouteError::MissingCookie)?;

    let link = repo
        .upstream_oauth_link()
        .lookup(link_id)
        .await?
        .ok_or(RouteError::LinkNotFound)?;

    let upstream_session = repo
        .upstream_oauth_session()
        .lookup(session_id)
        .await?
        .ok_or(RouteError::SessionNotFound(session_id))?;

    // This checks that we're in a browser session which is allowed to consume this
    // link: the upstream auth session should have been started in this browser.
    if upstream_session.link_id() != Some(link.id) {
        return Err(RouteError::SessionNotFound(session_id));
    }

    if upstream_session.is_consumed() {
        return Err(RouteError::SessionConsumed(session_id));
    }

    let (csrf_token, cookie_jar) = cookie_jar.csrf_token(&clock, &mut rng);
    let (user_session_info, cookie_jar) = cookie_jar.session_info();
    let maybe_user_session = user_session_info.load_active_session(&mut repo).await?;
    let form_state = form.to_form_state();

    match (maybe_user_session, link.user_id, form) {
        (Some(session), None, FormData::Link) => {
            // The user is already logged in, the link is not linked to any user, and the
            // user asked to link their account.
            repo.upstream_oauth_link()
                .associate_to_user(&link, &session.user)
                .await?;

            let upstream_session = repo
                .upstream_oauth_session()
                .consume(&clock, upstream_session, &session)
                .await?;

            repo.browser_session()
                .authenticate_with_upstream(&mut rng, &clock, &session, &upstream_session)
                .await?;

            let post_auth_action = OptionalPostAuthAction {
                post_auth_action: post_auth_action.cloned(),
            };

            let cookie_jar = sessions_cookie
                .consume_link(link_id)?
                .save(cookie_jar, &clock);
            let cookie_jar = cookie_jar.set_session(&session);

            repo.save().await?;

            Ok((cookie_jar, post_auth_action.go_next(&url_builder)).into_response())
        }

        (
            None,
            None,
            FormData::Register {
                username,
                import_email,
                import_display_name,
                accept_terms,
            },
        ) => {
            // The user got the form to register a new account, and is not logged in.
            // Depending on the claims_imports, we've let the user choose their username,
            // choose whether they want to import the email and display name, or
            // not.

            // Those fields are Some("on") if the checkbox is checked
            let import_email = import_email.is_some();
            let import_display_name = import_display_name.is_some();
            let accept_terms = accept_terms.is_some();

            let id_token = upstream_session.id_token().map(Jwt::try_from).transpose()?;

            let provider = repo
                .upstream_oauth_provider()
                .lookup(link.provider_id)
                .await?
                .ok_or(RouteError::ProviderNotFound(link.provider_id))?;

            // Let's try to import the claims from the ID token
            let env = environment();

            let mut context = AttributeMappingContext::new();
            if let Some(id_token) = id_token {
                let (_, payload) = id_token.into_parts();
                context = context.with_id_token_claims(payload);
            }
            if let Some(extra_callback_parameters) = upstream_session.extra_callback_parameters() {
                context = context.with_extra_callback_parameters(extra_callback_parameters.clone());
            }
            if let Some(userinfo) = upstream_session.userinfo() {
                context = context.with_userinfo_claims(userinfo.clone());
            }
            let context = context.build();

            // Create a template context in case we need to re-render because of an error
            let mut ctx = UpstreamRegister::new(link.clone(), provider.clone());

            let display_name = if provider
                .claims_imports
                .displayname
                .should_import(import_display_name)
            {
                let template = provider
                    .claims_imports
                    .displayname
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_DISPLAYNAME_TEMPLATE);

                render_attribute_template(
                    &env,
                    template,
                    &context,
                    provider.claims_imports.displayname.is_required(),
                )?
            } else {
                None
            };

            if let Some(ref display_name) = display_name {
                ctx = ctx.with_display_name(
                    display_name.clone(),
                    provider.claims_imports.displayname.is_forced_or_required(),
                );
            }

            let email = if provider.claims_imports.email.should_import(import_email) {
                let template = provider
                    .claims_imports
                    .email
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_EMAIL_TEMPLATE);

                render_attribute_template(
                    &env,
                    template,
                    &context,
                    provider.claims_imports.email.is_required(),
                )?
            } else {
                None
            };

            if let Some(ref email) = email {
                ctx = ctx.with_email(
                    email.clone(),
                    provider.claims_imports.email.is_forced_or_required(),
                );
            }

            let username = if provider.claims_imports.localpart.is_forced_or_required() {
                let template = provider
                    .claims_imports
                    .localpart
                    .template
                    .as_deref()
                    .unwrap_or(DEFAULT_LOCALPART_TEMPLATE);

                render_attribute_template(&env, template, &context, true)?
            } else {
                // If there is no forced username, we can use the one the user entered
                username
            }
            .unwrap_or_default();

            // Validate the form
            let form_state = {
                let mut form_state = form_state;
                let mut homeserver_denied_username = false;
                if username.is_empty() {
                    form_state.add_error_on_field(
                        mas_templates::UpstreamRegisterFormField::Username,
                        FieldError::Required,
                    );
                } else if repo.user().exists(&username).await? {
                    form_state.add_error_on_field(
                        mas_templates::UpstreamRegisterFormField::Username,
                        FieldError::Exists,
                    );
                } else if !homeserver
                    .is_localpart_available(&username)
                    .await
                    .map_err(RouteError::HomeserverConnection)?
                {
                    // The user already exists on the homeserver
                    tracing::warn!(
                        %username,
                        "Homeserver denied username provided by user"
                    );

                    // We defer adding the error on the field, until we know whether we had another
                    // error from the policy, to avoid showing both
                    homeserver_denied_username = true;
                }

                // If we have a TOS in the config, make sure the user has accepted it
                if site_config.tos_uri.is_some() && !accept_terms {
                    form_state.add_error_on_field(
                        mas_templates::UpstreamRegisterFormField::AcceptTerms,
                        FieldError::Required,
                    );
                }

                // Policy check
                let res = policy
                    .evaluate_register(mas_policy::RegisterInput {
                        registration_method: mas_policy::RegistrationMethod::UpstreamOAuth2,
                        username: &username,
                        email: email.as_deref(),
                        requester: mas_policy::Requester {
                            ip_address: activity_tracker.ip(),
                            user_agent: user_agent.clone(),
                        },
                    })
                    .await?;

                for violation in res.violations {
                    match violation.field.as_deref() {
                        Some("username") => {
                            // If the homeserver denied the username, but we also had an error on
                            // the policy side, we don't want to show
                            // both, so we reset the state here
                            homeserver_denied_username = false;
                            form_state.add_error_on_field(
                                mas_templates::UpstreamRegisterFormField::Username,
                                FieldError::Policy {
                                    code: violation.variant.map(|c| c.as_str()),
                                    message: violation.msg,
                                },
                            );
                        }
                        _ => form_state.add_error_on_form(FormError::Policy {
                            code: violation.variant.map(|c| c.as_str()),
                            message: violation.msg,
                        }),
                    }
                }

                if homeserver_denied_username {
                    // XXX: we may want to return different errors like "this username is reserved"
                    form_state.add_error_on_field(
                        mas_templates::UpstreamRegisterFormField::Username,
                        FieldError::Exists,
                    );
                }

                form_state
            };

            if !form_state.is_valid() {
                let ctx = ctx
                    .with_form_state(form_state)
                    .with_csrf(csrf_token.form_value())
                    .with_language(locale);

                return Ok((
                    cookie_jar,
                    Html(templates.render_upstream_oauth2_do_register(&ctx)?),
                )
                    .into_response());
            }

            REGISTRATION_COUNTER.add(1, &[KeyValue::new(PROVIDER, provider.id.to_string())]);

            let mut registration = prepare_user_registration(
                &mut rng,
                &clock,
                &mut repo,
                upstream_session,
                username,
                display_name,
                email,
                activity_tracker.ip(),
                user_agent,
                post_auth_action.map(|action| serde_json::json!(action)),
            )
            .await?;

            if let Some(terms_url) = &site_config.tos_uri {
                registration = repo
                    .user_registration()
                    .set_terms_url(registration, terms_url.clone())
                    .await?;
            }

            let registrations = UserRegistrationSessionsCookie::load(&cookie_jar);

            let cookie_jar = sessions_cookie
                .consume_link(link_id)?
                .save(cookie_jar, &clock);

            let cookie_jar = registrations.add(&registration).save(cookie_jar, &clock);

            repo.save().await?;

            // Redirect to the user registration flow, in case we have any other step to
            // finish
            Ok((
                cookie_jar,
                url_builder.redirect(&mas_router::RegisterFinish::new(registration.id)),
            )
                .into_response())
        }

        _ => Err(RouteError::InvalidFormAction),
    }
}

/// Create a user registration using attributes got from the upstream
/// authorization session
async fn prepare_user_registration(
    rng: &mut BoxRng,
    clock: &BoxClock,
    repo: &mut BoxRepository,
    upstream_session: UpstreamOAuthAuthorizationSession,
    localpart: String,
    displayname: Option<String>,
    email: Option<String>,
    ip_address: Option<IpAddr>,
    user_agent: Option<String>,
    post_auth_action: Option<serde_json::Value>,
) -> Result<UserRegistration, RouteError> {
    let mut registration = repo
        .user_registration()
        .add(
            rng,
            clock,
            localpart,
            ip_address,
            user_agent,
            post_auth_action,
        )
        .await?;

    // If we have an email, add an email authentication and complete it
    if let Some(email) = email {
        let authentication = repo
            .user_email()
            .add_authentication_for_registration(rng, clock, email, &registration)
            .await?;
        let authentication = repo
            .user_email()
            .complete_authentication_with_upstream(clock, authentication, &upstream_session)
            .await?;

        registration = repo
            .user_registration()
            .set_email_authentication(registration, &authentication)
            .await?;
    }

    // If we have a display name, add it to the registration
    if let Some(name) = displayname {
        registration = repo
            .user_registration()
            .set_display_name(registration, name)
            .await?;
    }

    let registration = repo
        .user_registration()
        .set_upstream_oauth_authorization_session(registration, &upstream_session)
        .await?;

    Ok(registration)
}

//:tchap:
/// Validates if an email is allowed to register on this Tchap server.
///
/// # Returns
/// - `Ok(Some(ErrorContext))` - An error context if email is not allowed
/// - `Ok(None)` - Email is allowed, user can proceed
async fn validate_email_for_server(
    email: &str,
    homeserver: &Arc<dyn HomeserverConnection>,
    tchap_config: &TchapConfig,
    locale: &mas_i18n::DataLocale,
    //:tchap: login_hint to enrich the error message
    login_hint: Option<&str>,
) -> Result<Option<ErrorContext>, RouteError> {
    let server_name = homeserver.homeserver();
    let email_result = check_email_allowed(email, server_name, tchap_config).await;

    match email_result {
        Ok(EmailAllowedResult::Allowed) => {
            // Email is allowed, continue
            Ok(None)
        }
        Ok(EmailAllowedResult::WrongServer {
            wrong_server_name,
            correct_server_name,
        }) => {
            // Email is mapped to a different server
            let ctx = ErrorContext::new()
                .with_code("wrong_server")
                .with_description(tchap::wrong_server_message(
                    email,
                    &correct_server_name,
                    &wrong_server_name,
                    login_hint,
                ))
                .with_details(
                    "Veuillez-vous contacter le support de Tchap support@tchap.beta.gouv.fr"
                        .to_owned(),
                )
                .with_language(locale);

            Ok(Some(ctx))
        }
        Ok(EmailAllowedResult::InvitationMissing) => {
            // Server requires an invitation that is not present
            let ctx = ErrorContext::new()
                .with_code("invitation_missing")
                .with_description("Vous avez besoin d'une invitation pour accéder à Tchap.".to_owned())
                .with_details("Les partenaires externes peuvent accéder à Tchap uniquement avec une invitation d'un agent public.".to_owned())
                .with_language(locale);

            Ok(Some(ctx))
        }
        Err(_) => {
            let ctx = ErrorContext::new()
                .with_code("Identity Server Error")
                .with_description("Impossible de contacter le serveur d'identité".to_owned())
                .with_details(
                    "Veuillez réessayer ou contacter le support de Tchap support@tchap.beta.gouv.fr"
                        .to_owned(),
                )
                .with_language(locale);
            Ok(Some(ctx))
        }
    }
}

/// Build the minijinja attribute-mapping context from an upstream session
/// (id_token claims merged with userinfo claims, plus extra callback params).
fn attribute_mapping_context(
    upstream_session: &UpstreamOAuthAuthorizationSession,
) -> Result<minijinja::Value, RouteError> {
    let id_token = upstream_session.id_token().map(Jwt::try_from).transpose()?;

    let mut context = AttributeMappingContext::new();
    if let Some(id_token) = id_token {
        let (_, payload) = id_token.into_parts();
        context = context.with_id_token_claims(payload);
    }
    if let Some(extra_callback_parameters) = upstream_session.extra_callback_parameters() {
        context = context.with_extra_callback_parameters(extra_callback_parameters.clone());
    }
    if let Some(userinfo) = upstream_session.userinfo() {
        context = context.with_userinfo_claims(userinfo.clone());
    }
    Ok(context.build())
}

/// Extracts an email from an OAuth upstream session
///
/// # Returns
/// - Ok(Some(email)) - Email was successfully extracted
/// - Ok(None) - No email could be extracted but it wasn't required
/// - Err(_) - An error occurred during extraction (e.g., template rendering
///   failed)
fn extract_email_from_oauth_session(
    env: &Environment,
    upstream_session: &UpstreamOAuthAuthorizationSession,
    provider: &mas_data_model::UpstreamOAuthProvider,
) -> Result<Option<String>, RouteError> {
    let context = attribute_mapping_context(upstream_session)?;

    let template = provider
        .claims_imports
        .email
        .template
        .as_deref()
        .unwrap_or(DEFAULT_EMAIL_TEMPLATE);

    render_attribute_template(
        env,
        template,
        &context,
        provider.claims_imports.email.is_required(),
    )
}

/// On SSO login with an already-linked account (same upstream subject), sync
/// the user's email and display name from the current upstream claims when
/// the email changed. The link and the MXID are left unchanged.
async fn sync_upstream_email_and_displayname(
    rng: &mut BoxRng,
    clock: &BoxClock,
    repo: &mut BoxRepository,
    user: &mas_data_model::User,
    upstream_session: &UpstreamOAuthAuthorizationSession,
    link: &mas_data_model::UpstreamOAuthLink,
) -> Result<(), RouteError> {
    let provider = repo
        .upstream_oauth_provider()
        .lookup(link.provider_id)
        .await?
        .ok_or(RouteError::ProviderNotFound(link.provider_id))?;

    let env = environment();

    let context = attribute_mapping_context(upstream_session)?;

    // The link is the anchor: the current upstream subject must still match the
    // subject stored on the link before we touch the linked user.
    let subject_template = provider
        .claims_imports
        .subject
        .template
        .as_deref()
        .unwrap_or("{{ user.sub }}");
    // fail closed: if the subject cannot be rendered, do not touch the user
    let Ok(Some(subject)) = render_attribute_template(&env, subject_template, &context, false)
    else {
        return Ok(());
    };
    if subject != link.subject {
        tracing::warn!(
            upstream_oauth_link.id = %link.id,
            "Upstream subject does not match the link subject, not syncing"
        );
        return Ok(());
    }

    let email_template = provider
        .claims_imports
        .email
        .template
        .as_deref()
        .unwrap_or(DEFAULT_EMAIL_TEMPLATE);

    // best-effort: a missing/invalid upstream email must not break the login
    let Ok(Some(email)) = render_attribute_template(&env, email_template, &context, false) else {
        return Ok(());
    };

    if let Some(existing) = repo.user_email().find_by_email(&email).await? {
        // already attached to this account: nothing to do; never attach an
        // email already bound to another account
        if existing.user_id != user.id {
            tracing::warn!(
                user.id = %user.id,
                upstream_oauth_link.id = %link.id,
                "Upstream email is already bound to another user, not syncing"
            );
        }
        return Ok(());
    }

    // the new upstream email becomes the only one: drop the old addresses first
    let old_emails = repo.user_email().all(user).await?;
    for old in old_emails {
        if old.email != email {
            repo.user_email().remove(old).await?;
        }
    }
    repo.user_email().add(rng, clock, user, email).await?;

    // update the user display name 
    let mut job = ProvisionUserJob::new(user);
    if !provider.claims_imports.displayname.ignore() {
        let displayname_template = provider
            .claims_imports
            .displayname
            .template
            .as_deref()
            .unwrap_or(DEFAULT_DISPLAYNAME_TEMPLATE);
        if let Some(displayname) =
            render_attribute_template(&env, displayname_template, &context, false)?
        {
            job = job.set_display_name(displayname);
        }
    }
    repo.queue_job().schedule_job(rng, clock, job).await?;

    tracing::info!(
        user.id = %user.id,
        upstream_oauth_link.id = %link.id,
        "Upstream email changed for a linked account, synced email and display name"
    );

    Ok(())
}

//:tchap: end

//:tchap:
///real function used when not testing
#[cfg(not(test))]
async fn check_email_allowed(
    email: &str,
    server_name: &str,
    tchap_config: &TchapConfig,
) -> Result<EmailAllowedResult, anyhow::Error> {
    tchap::is_email_allowed(email, server_name, tchap_config).await
}
///mock function used when testing
#[cfg(test)]
async fn check_email_allowed(
    email: &str,
    _server_name: &str,
    _tchap_config: &TchapConfig,
) -> Result<EmailAllowedResult, anyhow::Error> {
    if email == "wrong_server@example.com" {
        Ok(EmailAllowedResult::WrongServer {
            correct_server_name: "test".to_owned(),
            wrong_server_name: "test".to_owned(),
        })
    } else {
        Ok(EmailAllowedResult::Allowed)
    }
}
//:tchap:end

#[cfg(test)]
mod tests {
    use hyper::{Request, Response, StatusCode, header::CONTENT_TYPE};
    use mas_data_model::{
        UpstreamOAuthAuthorizationSession, UpstreamOAuthLink, UpstreamOAuthProviderClaimsImports,
        UpstreamOAuthProviderImportPreference, UpstreamOAuthProviderLocalpartPreference,
        UpstreamOAuthProviderTokenAuthMethod, UserEmailAuthentication, UserRegistration,
    };
    use mas_iana::jose::JsonWebSignatureAlg;
    use mas_jose::jwt::{JsonWebSignatureHeader, Jwt};
    use mas_keystore::Keystore;
    use mas_router::Route;
    use mas_storage::{
        Pagination, Repository, RepositoryError,
        upstream_oauth2::{UpstreamOAuthLinkFilter, UpstreamOAuthProviderParams},
        user::UserEmailFilter,
    };
    use oauth2_types::scope::{OPENID, Scope};
    use rand_chacha::ChaChaRng;
    use serde_json::Value;
    use sqlx::PgPool;
    use ulid::Ulid;

    use super::UpstreamSessionsCookie;
    use crate::test_utils::{CookieHelper, RequestBuilderExt, ResponseExt, TestState, setup};

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_register(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Force,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::default(),
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Force,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": "john",
            "email": "john@example.com",
            "email_verified": true,
        });

        // Grab a key to sign the id_token
        // We could generate a key on the fly, but because we have one available here,
        // why not use it?
        let key = state
            .key_store
            .signing_key_for_algorithm(&JsonWebSignatureAlg::Rs256)
            .unwrap();

        let signer = key
            .params()
            .signing_key_for_alg(&JsonWebSignatureAlg::Rs256)
            .unwrap();
        let header = JsonWebSignatureHeader::new(JsonWebSignatureAlg::Rs256);
        let id_token =
            Jwt::sign_with_rng(&mut rng, header, id_token_claims.clone(), &signer).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    ui_order: 0,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let session = repo
            .upstream_oauth_session()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                "state".to_owned(),
                None,
                None,
            )
            .await
            .unwrap();

        let link = repo
            .upstream_oauth_link()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                "subject".to_owned(),
                None,
            )
            .await
            .unwrap();

        let session = repo
            .upstream_oauth_session()
            .complete_with_link(
                &state.clock,
                session,
                &link,
                Some(id_token.into_string()),
                Some(id_token_claims),
                None,
                None,
            )
            .await
            .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::OK);
        response.assert_header_value(CONTENT_TYPE, "text/html; charset=utf-8");

        // Extract the CSRF token from the response body
        let csrf_token = response
            .body()
            .split("name=\"csrf\" value=\"")
            .nth(1)
            .unwrap()
            .split('\"')
            .next()
            .unwrap();

        let request = Request::post(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).form(
            serde_json::json!({
                "csrf": csrf_token,
                "action": "register",
                "import_email": "on",
                "accept_terms": "on",
            }),
        );
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);
        let location = response.headers().get(hyper::header::LOCATION).unwrap();
        // Grab the registration ID from the redirected URL:
        //   /register/steps/{id}/finish
        let registration_id: Ulid = str::from_utf8(location.as_bytes())
            .unwrap()
            .rsplit('/')
            .nth(1)
            .expect("Location to have two slashes")
            .parse()
            .expect("last segment of location to be a ULID");

        // Check that we have a registered user, with the email imported
        let mut repo = state.repository().await.unwrap();
        let registration: UserRegistration = repo
            .user_registration()
            .lookup(registration_id)
            .await
            .unwrap()
            .expect("user registration exists");

        assert_eq!(registration.password, None);
        assert_eq!(registration.completed_at, None);
        assert_eq!(registration.username, "john");

        let email_auth_id = registration
            .email_authentication_id
            .expect("registration should have an email authentication");
        let email_auth: UserEmailAuthentication = repo
            .user_email()
            .lookup_authentication(email_auth_id)
            .await
            .unwrap()
            .expect("email authentication should exist");
        assert_eq!(email_auth.email, "john@example.com");
        assert!(email_auth.completed_at.is_some());
    }

    //:tchap:
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_register_with_wrong_server_email(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Force,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::default(),
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Force,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": "john",
            "email": "wrong_server@example.com",
            "email_verified": true,
        });

        // Grab a key to sign the id_token
        // We could generate a key on the fly, but because we have one available here,
        // why not use it?
        let key = state
            .key_store
            .signing_key_for_algorithm(&JsonWebSignatureAlg::Rs256)
            .unwrap();

        let signer = key
            .params()
            .signing_key_for_alg(&JsonWebSignatureAlg::Rs256)
            .unwrap();
        let header = JsonWebSignatureHeader::new(JsonWebSignatureAlg::Rs256);
        let id_token =
            Jwt::sign_with_rng(&mut rng, header, id_token_claims.clone(), &signer).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    ui_order: 0,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let session = repo
            .upstream_oauth_session()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                "state".to_owned(),
                None,
                None,
            )
            .await
            .unwrap();

        let link = repo
            .upstream_oauth_link()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                "subject".to_owned(),
                None,
            )
            .await
            .unwrap();

        let session = repo
            .upstream_oauth_session()
            .complete_with_link(
                &state.clock,
                session,
                &link,
                Some(id_token.into_string()),
                Some(id_token_claims),
                None,
                None,
            )
            .await
            .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::OK);
        response.assert_header_value(CONTENT_TYPE, "text/html; charset=utf-8");

        assert!(response.body().contains("wrong_server"));
    }
    //:tchap: end

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_register_skip_confirmation(pool: PgPool) {
        // Same test as test_register, but checks that we get straight to the
        // registration flow skipping the confirmation
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            skip_confirmation: true,
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::default(),
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Force,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": "john",
            "email": "john@example.com",
            "email_verified": true,
        });

        // Grab a key to sign the id_token
        // We could generate a key on the fly, but because we have one available here,
        // why not use it?
        let key = state
            .key_store
            .signing_key_for_algorithm(&JsonWebSignatureAlg::Rs256)
            .unwrap();

        let signer = key
            .params()
            .signing_key_for_alg(&JsonWebSignatureAlg::Rs256)
            .unwrap();
        let header = JsonWebSignatureHeader::new(JsonWebSignatureAlg::Rs256);
        let id_token =
            Jwt::sign_with_rng(&mut rng, header, id_token_claims.clone(), &signer).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    ui_order: 0,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let session = repo
            .upstream_oauth_session()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                "state".to_owned(),
                None,
                None,
            )
            .await
            .unwrap();

        let link = repo
            .upstream_oauth_link()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                "subject".to_owned(),
                None,
            )
            .await
            .unwrap();

        let session = repo
            .upstream_oauth_session()
            .complete_with_link(
                &state.clock,
                session,
                &link,
                Some(id_token.into_string()),
                Some(id_token_claims),
                None,
                None,
            )
            .await
            .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        let location = response.headers().get(hyper::header::LOCATION).unwrap();
        // Grab the registration ID from the redirected URL:
        //   /register/steps/{id}/finish
        let registration_id: Ulid = str::from_utf8(location.as_bytes())
            .unwrap()
            .rsplit('/')
            .nth(1)
            .expect("Location to have two slashes")
            .parse()
            .expect("last segment of location to be a ULID");

        // Check that we have a registered user, with the email imported
        let mut repo = state.repository().await.unwrap();
        let registration: UserRegistration = repo
            .user_registration()
            .lookup(registration_id)
            .await
            .unwrap()
            .expect("user registration exists");

        assert_eq!(registration.password, None);
        assert_eq!(registration.completed_at, None);
        assert_eq!(registration.username, "john");

        let email_auth_id = registration
            .email_authentication_id
            .expect("registration should have an email authentication");
        let email_auth: UserEmailAuthentication = repo
            .user_email()
            .lookup_authentication(email_auth_id)
            .await
            .unwrap()
            .expect("email authentication should exist");
        assert_eq!(email_auth.email, "john@example.com");
        assert!(email_auth.completed_at.is_some());
    }

    //#[ignore = "Tchap links existing account by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account(pool: PgPool) {
        let existing_username = "john";
        let subject = "subject";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                // This is the important bit: this will automatically link
                // existing accounts if the localpart matches
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Add,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        //`preferred_username` matches an existing user's username
        let id_token_claims = serde_json::json!({
            "preferred_username": existing_username,
            "email": "any@example.com",
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        //provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        //:tchap:
        // matching is done on the email
        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, "any@example.com".to_owned())
            .await;
        //:tchap:

        repo.save().await.unwrap();

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);

        // Check that the existing user has the oidc link
        let mut repo = state.repository().await.unwrap();

        let link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("link exists");

        assert_eq!(link.user_id, Some(user.id));
    }

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_when_not_allowed_by_default(pool: PgPool) {
        let existing_username = "john";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::default(),
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        // `preferred_username` matches an existing user's username
        let id_token_claims = serde_json::json!({
            "preferred_username": existing_username,
            "email": "any@example.com",
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            "subject",
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        // Provision an user
        repo.user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::OK);
        response.assert_header_value(CONTENT_TYPE, "text/html; charset=utf-8");

        assert!(response.body().contains("Unexpected error"));
    }

    //:tchap:
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_by_email(pool: PgPool) {
        let existing_username = "john";
        let existing_oidc = "john";
        let subject = "subject";

        let email = "john@beta.gouv.fr";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Add,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        //in Tchap, matching is based on Email
        let id_token_claims = serde_json::json!({
            "preferred_username": existing_oidc,
            "email": email,
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        //provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        //in Tchap, matching is based on Email
        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, email.to_owned())
            .await;

        repo.save().await.unwrap();

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);

        // Check that the existing user has the oidc link
        let mut repo = state.repository().await.unwrap();

        let link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("link exists");

        assert_eq!(link.user_id, Some(user.id));
    }
    //:tchap: end

    //:tchap:
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_with_fallback_email(pool: PgPool) {
        let subject = "subject";

        let existing_username = "john";
        let oidc_username = "any";

        let existing_email = "john@beta.gouv.fr";
        let oidc_email = "john@numerique.gouv.fr";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Add,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": oidc_username,
            "email": oidc_email,
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        //provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, existing_email.to_owned())
            .await;

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        repo.save().await.unwrap();

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);

        // Check that the existing user has the oidc link
        let mut repo = state.repository().await.unwrap();

        let link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("link exists");

        assert_eq!(link.user_id, Some(user.id));

        // Check only one link searching subject by user
        let link_count = repo
            .upstream_oauth_link()
            .count(UpstreamOAuthLinkFilter::default().for_user(&user))
            .await
            .unwrap();

        assert_eq!(link_count, 1);

        //check that the user email is not updated with oidc email
        let page = repo
            .user_email()
            .list(UserEmailFilter::new().for_user(&user), Pagination::first(1))
            .await
            .unwrap();

        assert_eq!(page.edges.len(), 1);
        let email = page.edges.first().expect("email exists");

        assert_ne!(email.node.email, oidc_email);
    }
    //:tchap: end

    //:tchap:
    /// Scenario: a user who registered through a first upstream provider
    /// (e.g. `ProConnect`) logs in through a second upstream provider (its
    /// replacement), which returns the same email address but a different
    /// subject and username. The account must be reconciled by email: the
    /// second link is attached to the same user and no new account is created.
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_by_email_from_second_provider(pool: PgPool) {
        let existing_username = "john";
        // The username suggested by the second provider differs from the
        // existing localpart: the match must happen on the email address
        let second_provider_username = "john.doe";
        let first_provider_subject = "first-provider-subject";
        let second_provider_subject = "second-provider-subject";
        let email = "john@beta.gouv.fr";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Add,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        // The second provider returns the same email as the one used to
        // register with the first provider
        let id_token_claims = serde_json::json!({
            "preferred_username": second_provider_username,
            "email": email,
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision the two upstream providers
        let mut repo = state.repository().await.unwrap();
        let first_provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://proconnect.example.com/".to_owned()),
                    human_name: Some("ProConnect".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports: claims_imports.clone(),
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let second_provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://replacement.example.com/".to_owned()),
                    human_name: Some("Replacement".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 1,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        // Provision the upstream authorization session for the second provider
        // to setup cookies
        let (second_provider_link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &second_provider,
            second_provider_subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        // Provision an existing user, registered through the first provider
        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, email.to_owned())
            .await;

        let first_provider_link = repo
            .upstream_oauth_link()
            .add(
                &mut rng,
                &state.clock,
                &first_provider,
                first_provider_subject.to_owned(),
                None,
            )
            .await
            .unwrap();
        repo.upstream_oauth_link()
            .associate_to_user(&first_provider_link, &user)
            .await
            .unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(
                session.id,
                second_provider.id,
                "state".to_owned(),
                None,
                None,
            )
            .add_link_to_session(session.id, second_provider_link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        repo.save().await.unwrap();

        let request =
            Request::get(&*mas_router::UpstreamOAuth2Link::new(second_provider_link.id).path())
                .empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);

        // The user is automatically linked and logged in
        response.assert_status(StatusCode::SEE_OTHER);

        let mut repo = state.repository().await.unwrap();

        // The link of the second provider is attached to the existing user
        let second_provider_link = repo
            .upstream_oauth_link()
            .find_by_subject(&second_provider, second_provider_subject)
            .await
            .unwrap()
            .expect("second provider link exists");

        assert_eq!(second_provider_link.user_id, Some(user.id));

        // The user now has one link per provider
        let link_count = repo
            .upstream_oauth_link()
            .count(UpstreamOAuthLinkFilter::default().for_user(&user))
            .await
            .unwrap();

        assert_eq!(link_count, 2);

        // The link of the first provider is left untouched
        let first_provider_link = repo
            .upstream_oauth_link()
            .find_by_subject(&first_provider, first_provider_subject)
            .await
            .unwrap()
            .expect("first provider link exists");

        assert_eq!(first_provider_link.user_id, Some(user.id));

        // No new account was created for the username suggested by the
        // second provider
        assert!(
            repo.user()
                .find_by_username(second_provider_username)
                .await
                .unwrap()
                .is_none()
        );
    }
    //:tchap: end

    fn sign_token(
        rng: &mut ChaChaRng,
        keystore: &Keystore,
        payload: Value,
    ) -> Result<Jwt<'static, Value>, mas_jose::jwt::JwtSignatureError> {
        let key = keystore
            .signing_key_for_algorithm(&JsonWebSignatureAlg::Rs256)
            .unwrap();

        let signer = key
            .params()
            .signing_key_for_alg(&JsonWebSignatureAlg::Rs256)
            .unwrap();

        let header = JsonWebSignatureHeader::new(JsonWebSignatureAlg::Rs256);

        Jwt::sign_with_rng(rng, header, payload, &signer)
    }

    async fn add_linked_upstream_session(
        rng: &mut ChaChaRng,
        clock: &impl mas_data_model::Clock,
        repo: &mut Box<dyn Repository<RepositoryError> + Send + Sync + 'static>,
        provider: &mas_data_model::UpstreamOAuthProvider,
        subject: &str,
        id_token: &str,
        id_token_claims: Value,
    ) -> Result<(UpstreamOAuthLink, UpstreamOAuthAuthorizationSession), anyhow::Error> {
        let session = repo
            .upstream_oauth_session()
            .add(
                rng,
                clock,
                provider,
                "state".to_owned(),
                None,
                Some("nonce".to_owned()),
            )
            .await?;

        let link = repo
            .upstream_oauth_link()
            .add(rng, clock, provider, subject.to_owned(), None)
            .await?;

        let session = repo
            .upstream_oauth_session()
            .complete_with_link(
                clock,
                session,
                &link,
                Some(id_token.to_owned()),
                Some(id_token_claims),
                None,
                None,
            )
            .await?;

        Ok((link, session))
    }

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_replace_conflict(pool: PgPool) {
        let existing_username = "john";
        let subject = "subject";
        let old_subject = "old_subject";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                // This will replace any existing links for this provider and user
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Replace,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": existing_username,
            "email": "any@example.com",
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        // Create an existing user
        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        //:tchap:
        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, "any@example.com".to_owned())
            .await;
        //:tchap: end

        // Create an existing link for this user and provider with a different subject
        let old_link = repo
            .upstream_oauth_link()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                old_subject.to_owned(),
                None,
            )
            .await
            .unwrap();

        repo.upstream_oauth_link()
            .associate_to_user(&old_link, &user)
            .await
            .unwrap();

        // Provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);

        // Check that the new link is associated with the existing user
        let mut repo = state.repository().await.unwrap();

        let new_link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("new link exists");

        assert_eq!(new_link.user_id, Some(user.id));

        // Check that the old link was removed
        let old_link_result = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, old_subject)
            .await
            .unwrap();

        assert!(
            old_link_result.is_none(),
            "Old link should have been removed"
        );
    }

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_set_conflict_success(pool: PgPool) {
        let existing_username = "john";
        let subject = "subject";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                // This will only link if there are no existing links for this provider and user
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Set,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": existing_username,
            "email": "any@example.com",
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        // Create an existing user (with no existing links for this provider)
        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        //:tchap:
        // matching is done on the email
        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, "any@example.com".to_owned())
            .await;
        //:tchap:

        // Provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);

        // Check that the new link is associated with the existing user
        let mut repo = state.repository().await.unwrap();

        let new_link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("new link exists");

        assert_eq!(new_link.user_id, Some(user.id));
    }

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_set_conflict_failure(pool: PgPool) {
        let existing_username = "john";
        let subject = "subject";
        let old_subject = "old_subject";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                // This will only link if there are no existing links for this provider and user
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Set,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": existing_username,
            "email": "any@example.com",
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        // Create an existing user
        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        //:tchap:
        // matching is done on the email
        let _user_email = repo
            .user_email()
            .add(&mut rng, &state.clock, &user, "any@example.com".to_owned())
            .await;
        //:tchap:

        // Create an existing link for this user and provider with a different subject
        let old_link = repo
            .upstream_oauth_link()
            .add(
                &mut rng,
                &state.clock,
                &provider,
                old_subject.to_owned(),
                None,
            )
            .await
            .unwrap();

        repo.upstream_oauth_link()
            .associate_to_user(&old_link, &user)
            .await
            .unwrap();

        // Provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);

        // Should return an error page because the user already has a link for this
        // provider
        response.assert_status(StatusCode::OK);
        response.assert_header_value(CONTENT_TYPE, "text/html; charset=utf-8");

        // Verify the error message is displayed
        assert!(response.body().contains("User exists"));
        assert!(response.body().contains("replacing upstream account links"));

        // Check that the new link was NOT associated with the existing user
        let mut repo = state.repository().await.unwrap();

        let new_link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("new link exists");

        // The new link should still not be associated with the user
        assert_eq!(new_link.user_id, None);

        // Check that the old link is still there
        let old_link_result = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, old_subject)
            .await
            .unwrap();

        assert!(old_link_result.is_some(), "Old link should still exist");
        assert_eq!(old_link_result.unwrap().user_id, Some(user.id));
    }

    //:tchap:
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_link_existing_account_when_emails_do_not_match(pool: PgPool) {
        let existing_username = "john";
        let subject = "subject";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Add,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        //`preferred_username` matches an existing user's username
        let id_token_claims = serde_json::json!({
            "preferred_username": existing_username,
            "email": "any@example.com",
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        // Provision a provider and a link
        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    ui_order: 0,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        //provision upstream authorization session to setup cookies
        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        //create use with different email
        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();

        let _user_email = repo
            .user_email()
            .add(
                &mut rng,
                &state.clock,
                &user,
                "any_other@example.com".to_owned(),
            )
            .await;

        repo.save().await.unwrap();

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::OK);
        response.assert_header_value(CONTENT_TYPE, "text/html; charset=utf-8");

        assert!(response.body().contains("Unexpected error"));
    }

    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_login_syncs_email_when_upstream_email_changed(pool: PgPool) {
        use mas_matrix::HomeserverConnection as _;

        let existing_username = "john";
        let subject = "subject";
        let old_email = "john@beta.gouv.fr";
        let new_email = "john.dupont@beta.gouv.fr";

        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let mut rng = state.rng();
        let cookies = CookieHelper::new();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::Add,
            },
            email: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: None,
            },
            displayname: UpstreamOAuthProviderImportPreference {
                action: mas_data_model::UpstreamOAuthProviderImportAction::Require,
                template: Some("{{ user.email | email_to_display_name }}".to_owned()),
            },
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "sub": subject,
            "preferred_username": existing_username,
            "email": new_email,
            "email_verified": true,
        });

        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    ui_order: 0,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let user = repo
            .user()
            .add(&mut rng, &state.clock, existing_username.to_owned())
            .await
            .unwrap();
        repo.user_email()
            .add(&mut rng, &state.clock, &user, old_email.to_owned())
            .await
            .unwrap();

        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            subject,
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();
        repo.upstream_oauth_link()
            .associate_to_user(&link, &user)
            .await
            .unwrap();

        repo.save().await.unwrap();

        let cookie_jar = state.cookie_jar();
        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(session.id, provider.id, "state".to_owned(), None, None)
            .add_link_to_session(session.id, link.id)
            .unwrap();
        let cookie_jar = upstream_sessions.save(cookie_jar, &state.clock);
        cookies.import(cookie_jar);

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let request = cookies.with_cookies(request);
        let response = state.request(request).await;
        cookies.save_cookies(&response);
        response.assert_status(StatusCode::SEE_OTHER);

        let mut repo = state.repository().await.unwrap();

        // the link still points to the same user: no new identity was created
        let link = repo
            .upstream_oauth_link()
            .find_by_subject(&provider, subject)
            .await
            .unwrap()
            .expect("link exists");
        assert_eq!(link.user_id, Some(user.id));

        // the new upstream email replaced the old one on the existing account
        let emails: Vec<String> = repo
            .user_email()
            .all(&user)
            .await
            .unwrap()
            .into_iter()
            .map(|user_email| user_email.email)
            .collect();
        assert_eq!(emails, vec![new_email.to_owned()]);

        // the old email was removed: it is no longer bound to any account
        assert!(
            repo.user_email()
                .find_by_email(old_email)
                .await
                .unwrap()
                .is_none()
        );

        // run the provision job: the homeserver user gets the new display name
        // derived from the new upstream email (MXID unchanged)
        state.run_jobs_in_queue().await;
        let hs_user = state
            .homeserver_connection
            .query_user(existing_username)
            .await
            .unwrap();
        let expected_displayname = tchap::email_to_display_name(new_email);
        assert_eq!(
            hs_user.displayname.as_deref(),
            Some(expected_displayname.as_str())
        );
    }
    //:tchap: end

    /// Provision a provider with the given claims imports, along with a
    /// completed upstream authorization session and its link, and load the
    /// upstream sessions cookie carrying the given username in the given cookie
    /// jar
    async fn carried_username_setup(
        state: &TestState,
        cookies: &CookieHelper,
        localpart: mas_data_model::UpstreamOAuthProviderImportAction,
        carried_username: &str,
        skip_confirmation: bool,
    ) -> UpstreamOAuthLink {
        let mut rng = state.rng();

        let claims_imports = UpstreamOAuthProviderClaimsImports {
            localpart: UpstreamOAuthProviderLocalpartPreference {
                action: localpart,
                template: None,
                on_conflict: mas_data_model::UpstreamOAuthProviderOnConflict::default(),
            },
            skip_confirmation,
            ..UpstreamOAuthProviderClaimsImports::default()
        };

        let id_token_claims = serde_json::json!({
            "preferred_username": "john",
        });
        let id_token = sign_token(&mut rng, &state.key_store, id_token_claims.clone()).unwrap();

        let mut repo = state.repository().await.unwrap();
        let provider = repo
            .upstream_oauth_provider()
            .add(
                &mut rng,
                &state.clock,
                UpstreamOAuthProviderParams {
                    issuer: Some("https://example.com/".to_owned()),
                    human_name: Some("Example Ltd.".to_owned()),
                    brand_name: None,
                    scope: Scope::from_iter([OPENID]),
                    token_endpoint_auth_method: UpstreamOAuthProviderTokenAuthMethod::None,
                    token_endpoint_signing_alg: None,
                    id_token_signed_response_alg: JsonWebSignatureAlg::Rs256,
                    client_id: "client".to_owned(),
                    encrypted_client_secret: None,
                    claims_imports,
                    authorization_endpoint_override: None,
                    token_endpoint_override: None,
                    userinfo_endpoint_override: None,
                    fetch_userinfo: false,
                    userinfo_signed_response_alg: None,
                    jwks_uri_override: None,
                    discovery_mode: mas_data_model::UpstreamOAuthProviderDiscoveryMode::Oidc,
                    pkce_mode: mas_data_model::UpstreamOAuthProviderPkceMode::Auto,
                    response_mode: None,
                    additional_authorization_parameters: Vec::new(),
                    forward_login_hint: false,
                    ui_order: 0,
                    on_backchannel_logout:
                        mas_data_model::UpstreamOAuthProviderOnBackchannelLogout::DoNothing,
                    registration_token_required: false,
                },
            )
            .await
            .unwrap();

        let (link, session) = add_linked_upstream_session(
            &mut rng,
            &state.clock,
            &mut repo,
            &provider,
            "subject",
            &id_token.into_string(),
            id_token_claims,
        )
        .await
        .unwrap();

        repo.save().await.unwrap();

        let upstream_sessions = UpstreamSessionsCookie::default()
            .add(
                session.id,
                provider.id,
                "state".to_owned(),
                None,
                Some(carried_username.to_owned()),
            )
            .add_link_to_session(session.id, link.id)
            .unwrap();
        cookies.import(upstream_sessions.save(state.cookie_jar(), &state.clock));

        link
    }

    /// A username carried through the flow prefills the registration form, and
    /// takes precedence over the username suggested by the provider
    //:tchap: Tchap matches SSO accounts by email; providers without an email
    // claim (like the one in this fixture) are not supported
    #[ignore = "Tchap matches SSO accounts by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_register_with_carried_username(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let cookies = CookieHelper::new();

        let link = carried_username_setup(
            &state,
            &cookies,
            mas_data_model::UpstreamOAuthProviderImportAction::Suggest,
            "alice",
            false,
        )
        .await;

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let response = state.request(cookies.with_cookies(request)).await;
        response.assert_status(StatusCode::OK);
        assert!(response.body().contains(r#"value="alice""#));
        assert!(!response.body().contains(r#"value="john""#));
    }

    /// A carried username prefills the form even when the provider is
    /// configured to ignore the localpart claim: it isn't a claim, it is what
    /// the user typed
    //:tchap: Tchap matches SSO accounts by email; providers without an email
    // claim (like the one in this fixture) are not supported
    #[ignore = "Tchap matches SSO accounts by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_register_with_carried_username_and_ignored_claim(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let cookies = CookieHelper::new();

        let link = carried_username_setup(
            &state,
            &cookies,
            mas_data_model::UpstreamOAuthProviderImportAction::Ignore,
            "alice",
            false,
        )
        .await;

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let response = state.request(cookies.with_cookies(request)).await;
        response.assert_status(StatusCode::OK);
        assert!(response.body().contains(r#"value="alice""#));
    }

    /// Providers which force the localpart ignore the carried username
    //:tchap: Tchap matches SSO accounts by email; providers without an email
    // claim (like the one in this fixture) are not supported
    #[ignore = "Tchap matches SSO accounts by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_carried_username_ignored_when_localpart_forced(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let cookies = CookieHelper::new();

        let link = carried_username_setup(
            &state,
            &cookies,
            mas_data_model::UpstreamOAuthProviderImportAction::Force,
            "alice",
            false,
        )
        .await;

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let response = state.request(cookies.with_cookies(request)).await;
        response.assert_status(StatusCode::OK);
        // The localpart is enforced by the provider, and displayed as a full MXID
        assert!(response.body().contains(r#"value="@john:"#));
        assert!(!response.body().contains("alice"));
    }

    /// A carried username which is already taken is dropped, and the user gets
    /// to pick another one
    //:tchap: Tchap matches SSO accounts by email; providers without an email
    // claim (like the one in this fixture) are not supported
    #[ignore = "Tchap matches SSO accounts by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_carried_username_dropped_when_taken(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let cookies = CookieHelper::new();

        let link = carried_username_setup(
            &state,
            &cookies,
            mas_data_model::UpstreamOAuthProviderImportAction::Suggest,
            "alice",
            false,
        )
        .await;

        let mut rng = state.rng();
        let mut repo = state.repository().await.unwrap();
        repo.user()
            .add(&mut rng, &state.clock, "alice".to_owned())
            .await
            .unwrap();
        repo.save().await.unwrap();

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let response = state.request(cookies.with_cookies(request)).await;
        response.assert_status(StatusCode::OK);
        assert!(!response.body().contains(r#"value="alice""#));
        assert!(!response.body().contains(r#"value="john""#));
    }

    /// Look up the user registration the response redirects to
    async fn lookup_registration(
        state: &TestState,
        response: &Response<String>,
    ) -> UserRegistration {
        let location = response.headers().get(hyper::header::LOCATION).unwrap();
        // The location is /register/steps/{id}/finish
        let registration_id: Ulid = str::from_utf8(location.as_bytes())
            .unwrap()
            .rsplit('/')
            .nth(1)
            .expect("Location to have two slashes")
            .parse()
            .expect("last segment of location to be a ULID");

        let mut repo = state.repository().await.unwrap();
        repo.user_registration()
            .lookup(registration_id)
            .await
            .unwrap()
            .expect("user registration exists")
    }

    /// A provider which skips the confirmation registers under the carried
    /// username, without showing the form
    //:tchap: Tchap matches SSO accounts by email; providers without an email
    // claim (like the one in this fixture) are not supported
    #[ignore = "Tchap matches SSO accounts by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_carried_username_with_skip_confirmation(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let cookies = CookieHelper::new();

        let link = carried_username_setup(
            &state,
            &cookies,
            mas_data_model::UpstreamOAuthProviderImportAction::Suggest,
            "alice",
            true,
        )
        .await;

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let response = state.request(cookies.with_cookies(request)).await;
        response.assert_status(StatusCode::SEE_OTHER);

        let registration = lookup_registration(&state, &response).await;
        assert_eq!(registration.username, "alice");
    }

    /// The carried username is what makes the registration possible when the
    /// provider ignores the localpart claim and skips the confirmation
    //:tchap: Tchap matches SSO accounts by email; providers without an email
    // claim (like the one in this fixture) are not supported
    #[ignore = "Tchap matches SSO accounts by email"]
    #[sqlx::test(migrator = "mas_storage_pg::MIGRATOR")]
    async fn test_carried_username_with_skip_confirmation_and_ignored_claim(pool: PgPool) {
        setup();
        let state = TestState::from_pool(pool).await.unwrap();
        let cookies = CookieHelper::new();

        let link = carried_username_setup(
            &state,
            &cookies,
            mas_data_model::UpstreamOAuthProviderImportAction::Ignore,
            "alice",
            true,
        )
        .await;

        let request = Request::get(&*mas_router::UpstreamOAuth2Link::new(link.id).path()).empty();
        let response = state.request(cookies.with_cookies(request)).await;
        response.assert_status(StatusCode::SEE_OTHER);

        let registration = lookup_registration(&state, &response).await;
        assert_eq!(registration.username, "alice");
    }
}
