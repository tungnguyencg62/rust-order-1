use axum::{Json, Router, extract::State, routing::post};
use serde::Serialize;

use crate::{
    auth::AuthUser,
    centrifugo,
    error::AppError,
    state::{self, AppState},
};

#[derive(Serialize)]
pub struct RealtimeTokenResponse {
    token: String,
    expires_in: i64,
}
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/realtime/token", post(issue_realtime_token))
}

pub async fn issue_realtime_token(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<RealtimeTokenResponse>, AppError> {
    let token = centrifugo::mint_connection_token(
        &user.claims.sub.to_string(),
        &state.config.centrifugo_client_token_secret,
    )
    .map_err(|e| {
        tracing::error!("failed to mint centrifugo connection token: {e}");
        AppError::Internal(format!("failed to mint centrifugo connection token: {e}"))
    })?;
    Ok(Json(RealtimeTokenResponse {
        token: token,
        expires_in: centrifugo::CONNECTION_TOKEN_TTL_SECS,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{make_claims, sign, test_state};
    use axum::extract::FromRequestParts;
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};

    #[sqlx::test]
    async fn issue_realtime_token_returns_token_verifiable_with_centrifugo_secret(
        pool: sqlx::PgPool,
    ) {
        let state = test_state(pool).await;
        let claims = make_claims("authenticated", serde_json::json!({}), 300);
        let token = sign(&claims, &state.config.jwt_secret);

        let auth_header = format!("Bearer {token}");
        let mut parts = crate::test_support::parts_with_auth_header(Some(&auth_header));
        let auth_user = AuthUser::from_request_parts(&mut parts, &state)
            .await
            .expect("token hợp lệ phải qua được extractor");

        let Json(resp) = issue_realtime_token(State(state.clone()), auth_user)
            .await
            .expect("mint phải thành công");

        assert_eq!(resp.expires_in, centrifugo::CONNECTION_TOKEN_TTL_SECS);

        let decoding_key =
            DecodingKey::from_secret(state.config.centrifugo_client_token_secret.as_bytes())
                .expect("tạo decoding key thất bại");
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_audience(&["authenticated"]);
        let decoded = decode::<serde_json::Value>(&resp.token, &decoding_key, &validation)
            .expect("token phải verify được bằng centrifugo secret");

        assert_eq!(
            decoded.claims["sub"].as_str().unwrap(),
            claims.sub.to_string()
        );
        assert_eq!(decoded.claims["aud"], "authenticated");

        let cross_decoding_key = DecodingKey::from_secret(state.config.jwt_secret.as_bytes())
            .expect("tạo decoding key thất bại");
        let cross_verify = decode::<serde_json::Value>(
            &resp.token,
            &cross_decoding_key,
            &Validation::new(Algorithm::HS256),
        );
        assert!(cross_verify.is_err());
    }
}
