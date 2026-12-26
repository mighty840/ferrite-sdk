pub mod oidc;
pub mod session;
pub mod state;

pub use oidc::{OidcClient, TokenSet};
pub use state::{AuthModeInfo, AuthState, AuthToken, UserInfo};

/// Ask the server how to sign in.
pub async fn discover() -> AuthState {
    let client = crate::api::ApiClient::new(&crate::api::client::api_url());
    // Assume basic auth if the server can't be reached.
    let auth_mode = client.get_auth_mode().await.unwrap_or(AuthModeInfo {
        mode: "basic".into(),
        authority: None,
        client_id: None,
    });
    AuthState::Unauthenticated { auth_mode }
}
