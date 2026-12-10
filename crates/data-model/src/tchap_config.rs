//
// MIT License
//
// Copyright (c) 2025, Direction interministérielle du numérique - Gouvernement
// Français
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to
// deal in the Software without restriction, including without limitation the
// rights to use, copy, modify, merge, publish, distribute, sublicense, and/or
// sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.
//

use url::Url;

/// Random tchap configuration we want accessible in various places.
#[derive(Debug, Clone)]
pub struct TchapConfig {
    /// Identity Server Url
    pub identity_server_url: Url,

    /// Fallback Rules to use when linking an upstream account
    pub email_lookup_fallback_rules: Vec<EmailLookupFallbackRule>,

    /// Tchap Web URL
    pub tchap_app_link: Url,

    /// Whether deactivated accounts can be reactivated
    pub allow_account_reactivation: bool,

    /// When set, only this upstream provider gets a button on the login page.
    pub login_button_provider_id: String,

    /// On SSO login with an already-linked account, sync the user's email and
    /// display name from the upstream claims when they changed (same sub,
    /// new email). The MXID is kept unchanged.
    pub update_sso_email_on_login: bool,
}

#[derive(PartialEq, Eq, Clone, Debug)]
pub struct EmailLookupFallbackRule {
    pub match_with: String,
    pub search: String,
}
