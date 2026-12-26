use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

/// Token set returned after successful OIDC authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    pub id_token: Option<String>,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub token_type: String,
}

/// OIDC client implementing the Authorization Code flow with PKCE.
pub struct OidcClient {
    pub client_id: String,
    pub authority: String,
    pub redirect_uri: String,
}

impl OidcClient {
    pub fn new(client_id: &str, authority: &str, redirect_uri: &str) -> Self {
        Self {
            client_id: client_id.to_string(),
            authority: authority.trim_end_matches('/').to_string(),
            redirect_uri: redirect_uri.to_string(),
        }
    }

    /// Generate a random string for PKCE code verifier.
    fn generate_verifier() -> String {
        let array = js_sys::Uint8Array::new_with_length(32);
        let crypto = web_sys::window()
            .expect("no window")
            .crypto()
            .expect("no crypto");
        crypto
            .get_random_values_with_array_buffer_view(&array)
            .expect("random values failed");
        let bytes: Vec<u8> = array.to_vec();
        base64url_encode(&bytes)
    }

    /// Compute SHA-256 hash for PKCE code challenge.
    async fn compute_challenge(verifier: &str) -> String {
        let window = web_sys::window().expect("no window");
        let crypto = window.crypto().expect("no crypto");
        let subtle = crypto.subtle();
        let data = js_sys::Uint8Array::from(verifier.as_bytes());
        let algorithm = js_sys::Object::new();
        js_sys::Reflect::set(
            &algorithm,
            &JsValue::from_str("name"),
            &JsValue::from_str("SHA-256"),
        )
        .unwrap();
        let promise = subtle
            .digest_with_object_and_buffer_source(&algorithm, &data)
            .expect("digest failed");
        let result = wasm_bindgen_futures::JsFuture::from(promise)
            .await
            .expect("digest promise failed");
        let hash = js_sys::Uint8Array::new(&result);
        base64url_encode(&hash.to_vec())
    }

    /// Start the OIDC login flow by redirecting to the authorization endpoint.
    pub async fn start_login(&self) {
        let verifier = Self::generate_verifier();
        let challenge = Self::compute_challenge(&verifier).await;

        // Store verifier in session storage for use after redirect
        if let Some(storage) = web_sys::window()
            .and_then(|w| w.session_storage().ok())
            .flatten()
        {
            let _ = storage.set_item("ferrite_pkce_verifier", &verifier);
        }

        if let Some(window) = web_sys::window() {
            let _ = window.location().set_href(&self.login_url(&challenge));
        }
    }

    fn login_url(&self, challenge: &str) -> String {
        format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&scope=openid%20profile&code_challenge={}&code_challenge_method=S256&state=ferrite",
            endpoint(&self.authority, "auth"), self.client_id, self.redirect_uri, challenge
        )
    }

    /// Exchange the authorization code for tokens.
    pub async fn handle_callback(&self, code: &str) -> Result<TokenSet, TokenError> {
        let storage = web_sys::window()
            .and_then(|w| w.session_storage().ok())
            .flatten()
            .ok_or_else(|| TokenError::local("Session storage unavailable"))?;
        let verifier = storage
            .get_item("ferrite_pkce_verifier")
            .ok()
            .flatten()
            .ok_or_else(|| TokenError::local("This sign-in was not started in this tab"))?;
        // A verifier is good for one exchange.
        let _ = storage.remove_item("ferrite_pkce_verifier");

        self.request_tokens(&[
            ("grant_type", "authorization_code"),
            ("client_id", &self.client_id),
            ("code", code),
            ("redirect_uri", &self.redirect_uri),
            ("code_verifier", &verifier),
        ])
        .await
    }

    /// Get a new access token with the refresh token.
    pub async fn refresh(&self, refresh_token: &str) -> Result<TokenSet, TokenError> {
        self.request_tokens(&[
            ("grant_type", "refresh_token"),
            ("client_id", &self.client_id),
            ("refresh_token", refresh_token),
        ])
        .await
    }

    async fn request_tokens(&self, params: &[(&str, &str)]) -> Result<TokenSet, TokenError> {
        let resp = reqwest::Client::new()
            .post(endpoint(&self.authority, "token"))
            .form(params)
            .send()
            .await
            .map_err(|e| TokenError::local(format!("Token request failed: {e}")))?;

        let status = resp.status();
        if status.is_success() {
            return resp
                .json()
                .await
                .map_err(|e| TokenError::local(format!("Failed to parse token response: {e}")));
        }
        let body = resp.text().await.unwrap_or_default();
        Err(TokenError {
            refused: status.is_client_error(),
            message: format!("Token exchange failed ({status}): {body}"),
        })
    }
}

/// Why there are no tokens.
#[derive(Debug)]
pub struct TokenError {
    /// The provider answered and said no; trying again won't help.
    pub refused: bool,
    pub message: String,
}

impl TokenError {
    fn local(message: impl Into<String>) -> Self {
        Self {
            refused: false,
            message: message.into(),
        }
    }
}

/// Keycloak's endpoint `name` for a realm (`<base>/realms/<realm>`), as the
/// server builds them.
fn endpoint(authority: &str, name: &str) -> String {
    format!("{authority}/protocol/openid-connect/{name}")
}

impl TokenSet {
    /// The user's name, for display only: the server checks the token.
    pub fn user_name(&self) -> Option<String> {
        let payload = self.access_token.split('.').nth(1)?;
        let claims: serde_json::Value = serde_json::from_slice(&base64url_decode(payload)?).ok()?;
        ["preferred_username", "name", "email"]
            .iter()
            .find_map(|key| claims[*key].as_str().map(String::from))
    }
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0);
    for c in input.trim_end_matches('=').bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn base64url_encode(input: &[u8]) -> String {
    let encoded = base64_encode(input);
    encoded
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_string()
}

fn base64_encode(input: &[u8]) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        result.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_keycloaks() {
        let oidc = OidcClient::new(
            "ferrite-dashboard",
            "https://auth.example.com/realms/ferrite/",
            "https://ferrite.example.com/callback",
        );
        assert_eq!(
            oidc.login_url("abc"),
            "https://auth.example.com/realms/ferrite/protocol/openid-connect/auth\
             ?response_type=code&client_id=ferrite-dashboard\
             &redirect_uri=https://ferrite.example.com/callback\
             &scope=openid%20profile&code_challenge=abc&code_challenge_method=S256&state=ferrite"
        );
        assert_eq!(
            endpoint(&oidc.authority, "token"),
            "https://auth.example.com/realms/ferrite/protocol/openid-connect/token"
        );
    }

    #[test]
    fn user_name_comes_from_the_token() {
        let tokens = |payload: &str| TokenSet {
            access_token: format!("e30.{}.sig", base64url_encode(payload.as_bytes())),
            id_token: None,
            refresh_token: None,
            expires_in: 300,
            token_type: "Bearer".into(),
        };
        let name = |payload: &str| tokens(payload).user_name();
        assert_eq!(
            name(r#"{"name":"Jörg Ø","preferred_username":"joerg"}"#).as_deref(),
            Some("joerg")
        );
        assert_eq!(name(r#"{"name":"Jörg Ø"}"#).as_deref(), Some("Jörg Ø"));
        assert_eq!(name(r#"{"sub":"1"}"#), None);
        assert_eq!(name("not json"), None);
    }
}
