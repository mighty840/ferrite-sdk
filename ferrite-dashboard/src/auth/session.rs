//! The signed-in session, kept in the tab's session storage, and its renewal.

use super::{AuthState, AuthToken, OidcClient, TokenSet, UserInfo};
use dioxus::prelude::*;

const TOKEN: &str = "ferrite_auth_token";
const KIND: &str = "ferrite_auth_type";
const USER: &str = "ferrite_auth_user";
const CLIENT_ID: &str = "ferrite_oidc_client_id";
const AUTHORITY: &str = "ferrite_oidc_authority";
const REFRESH_TOKEN: &str = "ferrite_oidc_refresh_token";
/// When to renew the access token, in milliseconds since the epoch.
const RENEW_AT: &str = "ferrite_oidc_renew_at";

const ALL: [&str; 7] = [
    TOKEN,
    KIND,
    USER,
    CLIENT_ID,
    AUTHORITY,
    REFRESH_TOKEN,
    RENEW_AT,
];

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok()?
}

fn get(key: &str) -> Option<String> {
    storage()?.get_item(key).ok()?
}

fn set(key: &str, value: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item(key, value);
    }
}

/// Forget the session.
pub fn clear() {
    if let Some(s) = storage() {
        for key in ALL {
            let _ = s.remove_item(key);
        }
    }
}

/// Remember which provider the login was started with, for the callback page
/// and for renewals.
pub fn store_provider(client_id: &str, authority: &str) {
    set(CLIENT_ID, client_id);
    set(AUTHORITY, authority);
}

/// Client for the provider the login was started with.
pub fn provider() -> Option<OidcClient> {
    let origin = web_sys::window()?.location().origin().ok()?;
    let client_id = get(CLIENT_ID).filter(|v| !v.is_empty())?;
    let authority = get(AUTHORITY).filter(|v| !v.is_empty())?;
    Some(OidcClient::new(
        &client_id,
        &authority,
        &format!("{origin}/callback"),
    ))
}

/// Store a fresh token set and return the state it signs the user in with.
pub fn store_tokens(tokens: TokenSet) -> AuthState {
    let user = tokens.user_name().unwrap_or_else(|| "SSO User".into());
    set(TOKEN, &tokens.access_token);
    set(KIND, "bearer");
    set(USER, &user);
    let renew_at = js_sys::Date::now() + renew_after_secs(tokens.expires_in) as f64 * 1000.0;
    set(RENEW_AT, &renew_at.to_string());
    match &tokens.refresh_token {
        Some(t) => set(REFRESH_TOKEN, t),
        None => {
            if let Some(s) = storage() {
                let _ = s.remove_item(REFRESH_TOKEN);
            }
        }
    }
    AuthState::Authenticated {
        user: UserInfo {
            name: user,
            email: None,
        },
        token: AuthToken::Bearer(tokens.access_token),
    }
}

/// The stored session, if there is one.
pub fn load() -> Option<AuthState> {
    let token = get(TOKEN)?;
    let token = match get(KIND)?.as_str() {
        "basic" => AuthToken::Basic(token),
        _ => AuthToken::Bearer(token),
    };
    Some(AuthState::Authenticated {
        user: UserInfo {
            name: get(USER)?,
            email: None,
        },
        token,
    })
}

/// Seconds to wait before renewing a token that lives for `expires_in`:
/// a minute before it ends, or after two thirds of a short life.
fn renew_after_secs(expires_in: u64) -> u64 {
    expires_in - (expires_in / 3).min(60)
}

pub enum Renewal {
    NotDue,
    Renewed(AuthState),
    /// The provider was not reachable. Worth another try.
    Unreachable,
    /// The provider ended the session: sign in again.
    Ended,
}

/// Renew the access token if it is due.
pub async fn renew_if_due() -> Renewal {
    let due = get(RENEW_AT)
        .and_then(|v| v.parse::<f64>().ok())
        .is_some_and(|at| js_sys::Date::now() >= at);
    if !due {
        return Renewal::NotDue;
    }
    let (Some(oidc), Some(refresh_token)) = (provider(), get(REFRESH_TOKEN)) else {
        return Renewal::Ended;
    };
    match oidc.refresh(&refresh_token).await {
        // Signed out while the request was under way.
        _ if get(REFRESH_TOKEN).is_none() => Renewal::NotDue,
        Ok(tokens) => Renewal::Renewed(store_tokens(tokens)),
        Err(e) if e.refused => Renewal::Ended,
        Err(_) => Renewal::Unreachable,
    }
}

/// Keep the session alive while the dashboard is open.
pub async fn keep_alive(mut auth: Signal<AuthState>) {
    loop {
        gloo_timers::future::TimeoutFuture::new(5_000).await;
        match renew_if_due().await {
            Renewal::NotDue | Renewal::Unreachable => {}
            Renewal::Renewed(state) => auth.set(state),
            Renewal::Ended => {
                clear();
                auth.set(super::discover().await);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::renew_after_secs;

    #[test]
    fn tokens_are_renewed_before_they_end() {
        assert_eq!(renew_after_secs(300), 240);
        assert_eq!(renew_after_secs(60), 40);
        assert_eq!(renew_after_secs(0), 0);
    }
}
