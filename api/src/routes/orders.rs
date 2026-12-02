use axum::extract::{Path, Query};
use axum::routing::patch;
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::{Merchant, RequireRole};
use crate::{
    auth::AuthUser,
    error::AppError,
    order_status::OrderStatus,
    repository::{
        self,
        order::{self, NewOrderItem},
    },
    state::AppState,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/orders", post(create_order).get(list_orders))
        .route("/v1/orders/{order_id}", get(get_order))
        .route("/v1/orders/{order_id}/status", patch(update_order_status))
        .route("/v1/orders/{order_id}/cancel", post(cancel_order))
}

#[derive(Deserialize)]
struct CreateOrderItemRequest {
    product_id: Uuid,
    quantity: i32,
}

#[derive(Deserialize)]
struct CreateOrderRequest {
    items: Vec<CreateOrderItemRequest>,
}

#[derive(Serialize)]
struct OrderItemResponse {
    product_id: Uuid,
    product_name: String,
    unit_price_cents: i32,
    quantity: i32,
}

#[derive(Serialize)]
struct OrderResponse {
    id: Uuid,
    status: OrderStatus,
    total_cents: i32,
    items: Vec<OrderItemResponse>,
    created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    created_at: DateTime<Utc>,
    id: Uuid,
}

fn encode_cursor(created_at: DateTime<Utc>, id: Uuid) -> String {
    let json = serde_json::to_vec(&Cursor { created_at, id }).unwrap();
    URL_SAFE_NO_PAD.encode(json)
}

fn decode_cursor(raw: &str) -> Result<Cursor, AppError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| AppError::BadRequest("cursor không hợp lệ".to_string()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| AppError::BadRequest("cursor không hợp lệ".to_string()))
}

#[derive(Deserialize)]
struct ListOrdersQuery {
    cursor: Option<String>,
    limit: Option<i64>,
}

#[derive(Serialize)]
struct OrderSummaryResponse {
    id: Uuid,
    status: OrderStatus,
    total_cents: i32,
    created_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct ListOrdersResponse {
    items: Vec<OrderSummaryResponse>,
    next_cursor: Option<String>,
}

fn build_order_response(
    order: repository::order::Order,
    items: Vec<repository::order::OrderItem>,
) -> OrderResponse {
    OrderResponse {
        id: order.id,
        status: order.status,
        total_cents: order.total_cents,
        items: items
            .into_iter()
            .map(|item| OrderItemResponse {
                product_id: item.product_id,
                product_name: item.product_name,
                unit_price_cents: item.unit_price_cents,
                quantity: item.quantity,
            })
            .collect(),
        created_at: order.created_at,
    }
}
#[derive(Deserialize)]
struct UpdateOrderStatusRequest {
    status: OrderStatus,
}

async fn update_order_status(
    State(state): State<AppState>,
    RequireRole { user, .. }: RequireRole<Merchant>,
    Path(order_id): Path<Uuid>,
    Json(body): Json<UpdateOrderStatusRequest>,
) -> Result<Json<OrderResponse>, AppError> {
    repository::profile::ensure_exists(&state.db, user.claims.sub).await?;

    let order =
        repository::order::update_status(&state.db, order_id, body.status, user.claims.sub).await?;
    let (_, items) = repository::order::find_by_id(&state.db, order_id)
        .await?
        .ok_or_else(|| AppError::Internal("order vừa cập nhật lại không tìm thấy".to_string()))?;

    Ok(Json(build_order_response(order, items)))
}

async fn create_order(
    State(state): State<AppState>,
    AuthUser { claims, .. }: AuthUser,
    headers: HeaderMap,
    Json(body): Json<CreateOrderRequest>,
) -> Result<(StatusCode, Json<OrderResponse>), AppError> {
    let idempotency_key = headers
        .get("Idempotency-Key")
        .ok_or_else(|| AppError::BadRequest("thiếu header Idempotency-Key".to_string()))?
        .to_str()
        .map_err(|_| AppError::BadRequest("header Idempotency-Key không hợp lệ".to_string()))?;

    repository::profile::ensure_exists(&state.db, claims.sub).await?;

    let items: Vec<NewOrderItem> = body
        .items
        .into_iter()
        .map(|i| NewOrderItem {
            product_id: i.product_id,
            quantity: i.quantity,
        })
        .collect();

    let (new_order, new_items, created) =
        order::create_or_get_by_idempotency_key(&state.db, claims.sub, idempotency_key, &items)
            .await?;

    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let response = build_order_response(new_order, new_items);
    Ok((status, Json(response)))
}

async fn get_order(
    State(state): State<AppState>,
    AuthUser { claims, .. }: AuthUser,
    Path(order_id): Path<Uuid>,
) -> Result<Json<OrderResponse>, AppError> {
    let (order, items) = repository::order::find_by_id(&state.db, order_id)
        .await?
        .filter(|(order, _)| order.customer_id == claims.sub)
        .ok_or_else(|| AppError::NotFound("đơn hàng không tồn tại".to_string()))?;
    Ok(Json(build_order_response(order, items)))
}

async fn list_orders(
    State(state): State<AppState>,
    AuthUser { claims, .. }: AuthUser,
    Query(query): Query<ListOrdersQuery>,
) -> Result<Json<ListOrdersResponse>, AppError> {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);

    let cursor: Option<Cursor> = query.cursor.as_deref().map(decode_cursor).transpose()?;
    let before = cursor.map(|c| (c.created_at, c.id));

    let mut orders =
        repository::order::list_for_customer(&state.db, claims.sub, before, limit + 1).await?;

    let next_cursor = if orders.len() as i64 > limit {
        orders.truncate(limit as usize);
        orders.last().map(|o| encode_cursor(o.created_at, o.id))
    } else {
        None
    };

    let items = orders
        .into_iter()
        .map(|o| OrderSummaryResponse {
            id: o.id,
            status: o.status,
            total_cents: o.total_cents,
            created_at: o.created_at,
        })
        .collect();

    Ok(Json(ListOrdersResponse { items, next_cursor }))
}

async fn cancel_order(
    State(state): State<AppState>,
    AuthUser { claims, .. }: AuthUser,
    Path(order_id): Path<Uuid>,
) -> Result<Json<OrderResponse>, AppError> {
    let order = repository::order::cancel_by_customer(&state.db, order_id, claims.sub).await?;
    let (_, items) = repository::order::find_by_id(&state.db, order_id)
        .await?
        .ok_or_else(|| AppError::Internal("order vừa hủy lại không tìm thấy".to_string()))?;

    Ok(Json(build_order_response(order, items)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{signup_and_login, test_state, unique_test_email};
    use axum::body::Body;
    use http_body_util::BodyExt;
    use sqlx::PgPool;
    use tower::ServiceExt;

    async fn seed_product(pool: &PgPool, name: &str, price_cents: i32) -> Uuid {
        sqlx::query_scalar("INSERT INTO products (name, price_cents) VALUES ($1, $2) RETURNING id")
            .bind(name)
            .bind(price_cents)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn create_order_requires_authentication(pool: PgPool) {
        let app = crate::routes::router(test_state(pool).await);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"items":[]}"#))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test]
    async fn create_order_succeeds_with_valid_items(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-create-order");
        let token = signup_and_login(&email, "TestPassword123!").await;

        let payload = serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 2 }] });
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .body(Body::from(payload.to_string()))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["total_cents"], 100_000);
        assert_eq!(json["status"], "pending");
    }

    #[sqlx::test]
    async fn create_order_rejects_empty_items(pool: PgPool) {
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-create-order-empty");
        let token = signup_and_login(&email, "TestPassword123!").await;

        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .body(Body::from(r#"{"items":[]}"#))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    #[sqlx::test]
    async fn create_order_requires_idempotency_key(pool: PgPool) {
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-order-no-idem");
        let token = signup_and_login(&email, "TestPassword123!").await;

        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"items":[]}"#))
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[sqlx::test]
    async fn create_order_is_idempotent_across_retries(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool.clone()).await);
        let email = unique_test_email("test-order-idem");
        let token = signup_and_login(&email, "TestPassword123!").await;
        let idempotency_key = Uuid::new_v4().to_string();

        let make_request = || {
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/orders")
                .header("Authorization", format!("Bearer {token}"))
                .header("Idempotency-Key", &idempotency_key)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 1 }] })
                        .to_string(),
                ))
                .unwrap()
        };

        let response = app.clone().oneshot(make_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let first: serde_json::Value = serde_json::from_slice(&body).unwrap();

        let response = app.oneshot(make_request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let second: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(first["id"], second["id"]);

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM orders")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }
    #[sqlx::test]
    async fn get_order_requires_authentication(pool: PgPool) {
        let app = crate::routes::router(test_state(pool).await);
        let request = axum::http::Request::builder()
            .uri(format!("/v1/orders/{}", Uuid::new_v4()))
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test]
    async fn get_order_succeeds_for_owner(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-get-order-owner");
        let token = signup_and_login(&email, "TestPassword123!").await;

        let create_request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {token}"))
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .header("Content-Type", "application/json")
            .body(Body::from(
                serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 1 }] })
                    .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(create_request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let order_id = created["id"].as_str().unwrap();

        let get_request = axum::http::Request::builder()
            .uri(format!("/v1/orders/{order_id}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(get_request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[sqlx::test]
    async fn get_order_returns_identical_404_for_missing_and_not_owned(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);

        let owner_email = unique_test_email("test-get-order-owner2");
        let owner_token = signup_and_login(&owner_email, "TestPassword123!").await;
        let stranger_email = unique_test_email("test-get-order-stranger");
        let stranger_token = signup_and_login(&stranger_email, "TestPassword123!").await;

        let create_request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {owner_token}"))
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .header("Content-Type", "application/json")
            .body(Body::from(
                serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 1 }] })
                    .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(create_request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let real_order_id = created["id"].as_str().unwrap().to_string();

        // Trường hợp 1: đơn có thật, nhưng không phải của stranger
        let not_owned_request = axum::http::Request::builder()
            .uri(format!("/v1/orders/{real_order_id}"))
            .header("Authorization", format!("Bearer {stranger_token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(not_owned_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let not_owned_body = response.into_body().collect().await.unwrap().to_bytes();

        // Trường hợp 2: đơn hoàn toàn không tồn tại, cùng stranger
        let missing_request = axum::http::Request::builder()
            .uri(format!("/v1/orders/{}", Uuid::new_v4()))
            .header("Authorization", format!("Bearer {stranger_token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(missing_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let missing_body = response.into_body().collect().await.unwrap().to_bytes();

        assert_eq!(
            not_owned_body, missing_body,
            "response của 'không phải chủ' và 'không tồn tại' phải giống hệt nhau từng byte"
        );
    }

    #[sqlx::test]
    async fn list_orders_only_returns_own_orders(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);

        let email_a = unique_test_email("test-list-a");
        let token_a = signup_and_login(&email_a, "TestPassword123!").await;
        let email_b = unique_test_email("test-list-b");
        let token_b = signup_and_login(&email_b, "TestPassword123!").await;

        let create_request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {token_a}"))
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .header("Content-Type", "application/json")
            .body(Body::from(
                serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 1 }] })
                    .to_string(),
            ))
            .unwrap();
        app.clone().oneshot(create_request).await.unwrap();

        let list_request = axum::http::Request::builder()
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {token_b}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(list_request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(
            json["items"].as_array().unwrap().len(),
            0,
            "B không được thấy đơn của A"
        );
    }

    #[sqlx::test]
    async fn list_orders_paginates_with_next_cursor(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-list-paginate");
        let token = signup_and_login(&email, "TestPassword123!").await;

        for _ in 0..3 {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri("/v1/orders")
                .header("Authorization", format!("Bearer {token}"))
                .header("Idempotency-Key", Uuid::new_v4().to_string())
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 1 }] })
                        .to_string(),
                ))
                .unwrap();
            app.clone().oneshot(request).await.unwrap();
        }

        let page1_request = axum::http::Request::builder()
            .uri("/v1/orders?limit=2")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(page1_request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let page1: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(page1["items"].as_array().unwrap().len(), 2);
        let next_cursor = page1["next_cursor"].as_str().unwrap();

        let page2_request = axum::http::Request::builder()
            .uri(format!("/v1/orders?limit=2&cursor={next_cursor}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(page2_request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let page2: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(page2["items"].as_array().unwrap().len(), 1);
        assert!(
            page2["next_cursor"].is_null(),
            "trang cuối phải có next_cursor = null"
        );
    }

    #[sqlx::test]
    async fn list_orders_rejects_garbage_cursor(pool: PgPool) {
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-list-bad-cursor");
        let token = signup_and_login(&email, "TestPassword123!").await;

        let request = axum::http::Request::builder()
            .uri("/v1/orders?cursor=khong-phai-base64-hop-le-!!!")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    async fn create_pending_order(app: &Router, product_id: Uuid, customer_token: &str) -> String {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("Authorization", format!("Bearer {customer_token}"))
            .header("Idempotency-Key", Uuid::new_v4().to_string())
            .header("Content-Type", "application/json")
            .body(Body::from(
                serde_json::json!({ "items": [{ "product_id": product_id, "quantity": 1 }] })
                    .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[sqlx::test]
    async fn update_order_status_requires_merchant_role(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-status-customer");
        let token = signup_and_login(&email, "TestPassword123!").await;
        let order_id = create_pending_order(&app, product_id, &token).await;

        let request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/v1/orders/{order_id}/status"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"confirmed"}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[sqlx::test]
    async fn merchant_can_confirm_pending_order(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let state = test_state(pool).await;
        let secret = state.config.jwt_secret.clone();
        let app = crate::routes::router(state);

        let email = unique_test_email("test-status-flow");
        let token = signup_and_login(&email, "TestPassword123!").await;
        let order_id = create_pending_order(&app, product_id, &token).await;

        let merchant_claims = crate::test_support::make_claims(
            "authenticated",
            serde_json::json!({"role":"merchant"}),
            300,
        );
        let merchant_token = crate::test_support::sign(&merchant_claims, &secret);

        let request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/v1/orders/{order_id}/status"))
            .header("Authorization", format!("Bearer {merchant_token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"confirmed"}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[sqlx::test]
    async fn merchant_cannot_skip_states(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let state = test_state(pool).await;
        let secret = state.config.jwt_secret.clone();
        let app = crate::routes::router(state);

        let email = unique_test_email("test-status-skip");
        let token = signup_and_login(&email, "TestPassword123!").await;
        let order_id = create_pending_order(&app, product_id, &token).await;

        let merchant_claims = crate::test_support::make_claims(
            "authenticated",
            serde_json::json!({"role":"merchant"}),
            300,
        );
        let merchant_token = crate::test_support::sign(&merchant_claims, &secret);

        let request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/v1/orders/{order_id}/status"))
            .header("Authorization", format!("Bearer {merchant_token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"delivering"}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[sqlx::test]
    async fn update_status_for_nonexistent_order_returns_404(pool: PgPool) {
        let state = test_state(pool).await;
        let secret = state.config.jwt_secret.clone();
        let app = crate::routes::router(state);

        let merchant_claims = crate::test_support::make_claims(
            "authenticated",
            serde_json::json!({"role":"merchant"}),
            300,
        );
        let merchant_token = crate::test_support::sign(&merchant_claims, &secret);

        let request = axum::http::Request::builder()
            .method("PATCH")
            .uri(format!("/v1/orders/{}/status", Uuid::new_v4()))
            .header("Authorization", format!("Bearer {merchant_token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(r#"{"status":"confirmed"}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    #[sqlx::test]
    async fn cancel_order_requires_authentication(pool: PgPool) {
        let app = crate::routes::router(test_state(pool).await);
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/orders/{}/cancel", Uuid::new_v4()))
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[sqlx::test]
    async fn owner_can_cancel_pending_order(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);
        let email = unique_test_email("test-cancel-owner");
        let token = signup_and_login(&email, "TestPassword123!").await;
        let order_id = create_pending_order(&app, product_id, &token).await;

        let request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/orders/{order_id}/cancel"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "cancelled");
    }

    #[sqlx::test]
    async fn cancel_returns_identical_404_for_missing_and_not_owned(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let app = crate::routes::router(test_state(pool).await);

        let owner_email = unique_test_email("test-cancel-owner2");
        let owner_token = signup_and_login(&owner_email, "TestPassword123!").await;
        let stranger_email = unique_test_email("test-cancel-stranger");
        let stranger_token = signup_and_login(&stranger_email, "TestPassword123!").await;
        let order_id = create_pending_order(&app, product_id, &owner_token).await;

        let not_owned_request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/orders/{order_id}/cancel"))
            .header("Authorization", format!("Bearer {stranger_token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(not_owned_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let not_owned_body = response.into_body().collect().await.unwrap().to_bytes();

        let missing_request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/orders/{}/cancel", Uuid::new_v4()))
            .header("Authorization", format!("Bearer {stranger_token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(missing_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let missing_body = response.into_body().collect().await.unwrap().to_bytes();

        assert_eq!(not_owned_body, missing_body);
    }

    #[sqlx::test]
    async fn cancel_rejects_order_already_preparing(pool: PgPool) {
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let state = test_state(pool).await;
        let secret = state.config.jwt_secret.clone();
        let app = crate::routes::router(state);

        let email = unique_test_email("test-cancel-preparing");
        let token = signup_and_login(&email, "TestPassword123!").await;
        let order_id = create_pending_order(&app, product_id, &token).await;

        let merchant_claims = crate::test_support::make_claims(
            "authenticated",
            serde_json::json!({"role":"merchant"}),
            300,
        );
        let merchant_token = crate::test_support::sign(&merchant_claims, &secret);
        for target in ["confirmed", "preparing"] {
            let request = axum::http::Request::builder()
                .method("PATCH")
                .uri(format!("/v1/orders/{order_id}/status"))
                .header("Authorization", format!("Bearer {merchant_token}"))
                .header("Content-Type", "application/json")
                .body(Body::from(format!(r#"{{"status":"{target}"}}"#)))
                .unwrap();
            app.clone().oneshot(request).await.unwrap();
        }

        let cancel_request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/orders/{order_id}/cancel"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(cancel_request).await.unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
}
