use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{error::AppError, order_status::OrderStatus};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Order {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub status: OrderStatus,
    pub total_cents: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OrderItem {
    pub id: Uuid,
    pub order_id: Uuid,
    pub product_id: Uuid,
    pub product_name: String,
    pub unit_price_cents: i32,
    pub quantity: i32,
}

pub struct NewOrderItem {
    pub product_id: Uuid,
    pub quantity: i32,
}

pub async fn create(
    pool: &PgPool,
    customer_id: Uuid,
    items: &[NewOrderItem],
) -> Result<(Order, Vec<OrderItem>), AppError> {
    let mut tx = pool.begin().await?;

    let result = create_within_tx(&mut tx, customer_id, items).await?;

    tx.commit().await?;

    Ok(result)
}

async fn create_within_tx(
    tx: &mut Transaction<'_, Postgres>,
    customer_id: Uuid,
    items: &[NewOrderItem],
) -> Result<(Order, Vec<OrderItem>), AppError> {
    if items.is_empty() {
        return Err(AppError::BadRequest(
            "đơn hàng phải có ít nhất một món".to_string(),
        ));
    }

    let mut staged = Vec::with_capacity(items.len());
    let mut total_cents: i64 = 0;

    for item in items {
        if item.quantity <= 0 {
            return Err(AppError::BadRequest(format!(
                "số lượng phải lớn hơn 0 (sản phẩm {})",
                item.product_id
            )));
        }

        let row: Option<(String, i32)> = sqlx::query_as(
            "SELECT name, price_cents FROM products WHERE id = $1 AND is_active = true FOR UPDATE",
        )
        .bind(item.product_id)
        .fetch_optional(&mut **tx)
        .await?;

        let (name, price_cents) = row.ok_or_else(|| {
            AppError::NotFound(format!(
                "sản phẩm {} không tồn tại hoặc đã ngừng bán",
                item.product_id
            ))
        })?;

        total_cents += price_cents as i64 * item.quantity as i64;
        staged.push((item.product_id, name, price_cents, item.quantity));
    }

    let total_cents = i32::try_from(total_cents).map_err(|_| {
        AppError::BadRequest("tổng tiền đơn hàng vượt quá giới hạn cho phép".to_string())
    })?;

    let order: Order = sqlx::query_as(
        "INSERT INTO orders (customer_id, total_cents) VALUES ($1, $2) 
        RETURNING id, customer_id, status, total_cents, created_at, updated_at",
    )
    .bind(customer_id)
    .bind(total_cents)
    .fetch_one(&mut **tx)
    .await?;

    let mut order_items = Vec::with_capacity(staged.len());

    for (product_id, name, price_cents, quantity) in staged {
        let inserted = sqlx::query_as(
            "INSERT INTO order_items (order_id, product_id, product_name, unit_price_cents, quantity)
            VALUES ($1, $2, $3, $4, $5)
            RETURNING id, order_id, product_id, product_name, unit_price_cents, quantity",
        )
        .bind(order.id)
        .bind(product_id)
        .bind(name)
        .bind(price_cents)
        .bind(quantity)
        .fetch_one(&mut **tx)
        .await?;

        order_items.push(inserted);
    }

    sqlx::query(
        "INSERT INTO order_events (order_id, from_status, to_status) 
    VALUES ($1, NULL, 'pending')",
    )
    .bind(order.id)
    .execute(&mut **tx)
    .await?;

    insert_outbox_event(
        tx,
        "order",
        order.id,
        "order.created",
        serde_json::json!({
            "order_id": order.id,
            "customer_id": order.customer_id,
            "status": order.status,
            "total_cents": order.total_cents,
        }),
    )
    .await?;

    Ok((order, order_items))
}

async fn find_order_id_by_key(pool: &PgPool, key: &str) -> Result<Option<Uuid>, AppError> {
    let order_id = sqlx::query_scalar("SELECT order_id FROM idempotency_keys WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(order_id)
}

pub async fn create_or_get_by_idempotency_key(
    pool: &PgPool,
    customer_id: Uuid,
    idempotency_key: &str,
    items: &[NewOrderItem],
) -> Result<(Order, Vec<OrderItem>, bool), AppError> {
    if let Some(order_id) = find_order_id_by_key(pool, idempotency_key).await? {
        let (order, order_items) = find_by_id(pool, order_id).await?.ok_or_else(|| {
            AppError::Internal("order tham chiếu bởi idempotency key không tồn tại".to_string())
        })?;
        return Ok((order, order_items, false));
    }

    let mut tx = pool.begin().await?;

    let (order, order_items) = create_within_tx(&mut tx, customer_id, items).await?;

    let claimed: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO idempotency_keys (key, order_id) VALUES ($1, $2)
         ON CONFLICT (key) DO NOTHING RETURNING order_id",
    )
    .bind(idempotency_key)
    .bind(order.id)
    .fetch_optional(&mut *tx)
    .await?;

    if claimed.is_none() {
        drop(tx);

        let winning_order_id = find_order_id_by_key(pool, idempotency_key)
            .await?
            .ok_or_else(|| {
                AppError::Internal("idempotency key biến mất ngay sau khi xung đột".to_string())
            })?;
        let (winning_order, winning_items) =
            find_by_id(pool, winning_order_id).await?.ok_or_else(|| {
                AppError::Internal("order của người thắng cuộc đua không tồn tại".to_string())
            })?;
        return Ok((winning_order, winning_items, false));
    }
    tx.commit().await?;

    Ok((order, order_items, true))
}

pub async fn find_by_id(
    pool: &PgPool,
    orider_id: Uuid,
) -> Result<Option<(Order, Vec<OrderItem>)>, AppError> {
    let order: Option<Order> = sqlx::query_as(
        "SELECT id, customer_id, status, total_cents, created_at, updated_at
    FROM orders WHERE id = $1",
    )
    .bind(orider_id)
    .fetch_optional(pool)
    .await?;

    let Some(order) = order else {
        return Ok(None);
    };
    let items = sqlx::query_as(
        "SELECT id, order_id, product_id, product_name, unit_price_cents, quantity
         FROM order_items WHERE order_id = $1 ORDER BY id",
    )
    .bind(orider_id)
    .fetch_all(pool)
    .await?;
    Ok(Some((order, items)))
}

pub async fn list_for_customer(
    pool: &PgPool,
    customer_id: Uuid,
    before: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> Result<Vec<Order>, AppError> {
    let orders: Vec<Order> = match before {
        Some((created_at, id)) => {
            sqlx::query_as(
                "SELECT id, customer_id, status, total_cents, created_at, updated_at
            FROM orders 
            WHERE customer_id = $1 AND (created_at, id) < ($2, $3)
            ORDER BY created_at DESC, id DESC
            LIMIT $4",
            )
            .bind(customer_id)
            .bind(created_at)
            .bind(id)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT id, customer_id, status, total_cents, created_at, updated_at
            FROM orders
            WHERE customer_id = $1
            ORDER BY created_at DESC, id DESC
            LIMIT $2",
            )
            .bind(customer_id)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(orders)
}

// pub async fn update_status(
//     pool: &PgPool,
//     order_id: Uuid,
//     to_status: OrderStatus,
//     actor_id: Uuid,
// ) -> Result<Order, AppError> {
//     let mut tx = pool.begin().await?;

//     let current: Option<Order> = sqlx::query_as(
//         "SELECT id, customer_id, status, total_cents, created_at, updated_at
//          FROM orders WHERE id = $1 FOR UPDATE",
//     )
//     .bind(order_id)
//     .fetch_optional(&mut *tx)
//     .await?;

//     let current =
//         current.ok_or_else(|| AppError::NotFound("đơn hàng không tồn tại".to_string()))?;

//     current.status.ensure_can_transition_to(to_status)?;

//     let updated: Order = sqlx::query_as(
//         "UPDATE orders SET status = $1, updated_at = now() WHERE id = $2
//          RETURNING id, customer_id, status, total_cents, created_at, updated_at",
//     )
//     .bind(to_status)
//     .bind(order_id)
//     .fetch_one(&mut *tx)
//     .await?;

//     sqlx::query(
//         "INSERT INTO order_events (order_id, from_status, to_status, actor_id) VALUES ($1, $2, $3, $4)",
//     )
//     .bind(order_id)
//     .bind(current.status)
//     .bind(to_status)
//     .bind(actor_id)
//     .execute(&mut *tx)
//     .await?;

//     insert_outbox_event(
//         &mut tx,
//         "order",
//         order_id,
//         "order.status_changed",
//         serde_json::json!({
//             "order_id": order_id,
//             "customer_id": current.customer_id,
//             "from_status": current.status,
//             "to_status": to_status,
//         }),
//     )
//     .await?;

//     tx.commit().await?;
//     Ok(updated)
// }
pub async fn update_status(
    pool: &PgPool,
    order_id: Uuid,
    to_status: OrderStatus,
    actor_id: Uuid,
) -> Result<Order, AppError> {
    let mut tx = pool.begin().await?;
    let current = lock_order(&mut tx, order_id).await?;
    let updated = apply_transition(&mut tx, &current, to_status, actor_id).await?;
    tx.commit().await?;
    Ok(updated)
}

pub async fn cancel_by_customer(
    pool: &PgPool,
    order_id: Uuid,
    customer_id: Uuid,
) -> Result<Order, AppError> {
    let mut tx = pool.begin().await?;
    let current = lock_order(&mut tx, order_id).await?;

    if current.customer_id != customer_id {
        return Err(AppError::NotFound("đơn hàng không tồn tại".to_string()));
    }

    let updated = apply_transition(&mut tx, &current, OrderStatus::Cancelled, customer_id).await?;
    tx.commit().await?;
    Ok(updated)
}

async fn lock_order(tx: &mut Transaction<'_, Postgres>, order_id: Uuid) -> Result<Order, AppError> {
    let current: Option<Order> = sqlx::query_as(
        "SELECT id, customer_id, status, total_cents, created_at, updated_at
         FROM orders WHERE id = $1 FOR UPDATE",
    )
    .bind(order_id)
    .fetch_optional(&mut **tx)
    .await?;

    current.ok_or_else(|| AppError::NotFound("đơn hàng không tồn tại".to_string()))
}

async fn apply_transition(
    tx: &mut Transaction<'_, Postgres>,
    current: &Order,
    to_status: OrderStatus,
    actor_id: Uuid,
) -> Result<Order, AppError> {
    current.status.ensure_can_transition_to(to_status)?;

    let updated: Order = sqlx::query_as(
        "UPDATE orders SET status = $1, updated_at = now() WHERE id = $2
         RETURNING id, customer_id, status, total_cents, created_at, updated_at",
    )
    .bind(to_status)
    .bind(current.id)
    .fetch_one(&mut **tx)
    .await?;

    sqlx::query(
        "INSERT INTO order_events (order_id, from_status, to_status, actor_id) VALUES ($1, $2, $3, $4)",
    )
    .bind(current.id)
    .bind(current.status)
    .bind(to_status)
    .bind(actor_id)
    .execute(&mut **tx)
    .await?;

    insert_outbox_event(
        tx,
        "order",
        current.id,
        "order.status_changed",
        serde_json::json!({
            "order_id": current.id,
            "customer_id": current.customer_id,
            "from_status": current.status,
            "to_status": to_status,
        }),
    )
    .await?;

    Ok(updated)
}

async fn insert_outbox_event(
    tx: &mut Transaction<'_, Postgres>,
    aggregate_type: &str,
    aggregate_id: Uuid,
    event_type: &str,
    payload: serde_json::Value,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO outbox (aggregate_type, aggregate_id, event_type, payload) 
    VALUES ($1, $2, $3, $4)",
    )
    .bind(aggregate_type)
    .bind(aggregate_id)
    .bind(event_type)
    .bind(payload)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn seed_product(pool: &PgPool, name: &str, price_cents: i32) -> Uuid {
        sqlx::query_scalar("INSERT INTO products (name, price_cents) VALUES ($1, $2) RETURNING id")
            .bind(name)
            .bind(price_cents)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn seed_customer(pool: &PgPool) -> Uuid {
        let id = Uuid::new_v4();
        crate::repository::profile::ensure_exists(pool, id)
            .await
            .unwrap();
        id
    }

    #[sqlx::test]
    async fn create_fails_with_empty_items(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        assert!(matches!(
            create(&pool, customer_id, &[]).await,
            Err(AppError::BadRequest(_))
        ));
    }

    #[sqlx::test]
    async fn create_fails_with_zero_quantity(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let result = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 0,
            }],
        )
        .await;
        assert!(matches!(result, Err(AppError::BadRequest(_))));
    }

    #[sqlx::test]
    async fn create_fails_with_nonexistent_product(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;

        let result = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id: Uuid::new_v4(),
                quantity: 1,
            }],
        )
        .await;
        assert!(matches!(result, Err(AppError::NotFound(_))));
    }

    #[sqlx::test]
    async fn create_fails_with_inactive_product(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Ngừng bán", 10_000).await;
        sqlx::query("UPDATE products SET is_active = false WHERE id = $1")
            .bind(product_id)
            .execute(&pool)
            .await
            .unwrap();

        let result = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await;
        assert!(matches!(result, Err(AppError::NotFound(_))));
    }

    #[sqlx::test]
    async fn create_computes_total_and_snapshots_items(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let pho_id = seed_product(&pool, "Phở bò", 50_000).await;
        let tra_id = seed_product(&pool, "Trà đá", 10_000).await;

        let (order, items) = create(
            &pool,
            customer_id,
            &[
                NewOrderItem {
                    product_id: pho_id,
                    quantity: 2,
                },
                NewOrderItem {
                    product_id: tra_id,
                    quantity: 3,
                },
            ],
        )
        .await
        .unwrap();

        assert_eq!(order.total_cents, 2 * 50_000 + 3 * 10_000);
        assert_eq!(order.status, OrderStatus::Pending);
        assert_eq!(items.len(), 2);

        let pho_item = items.iter().find(|i| i.product_id == pho_id).unwrap();
        assert_eq!(pho_item.product_name, "Phở bò");
        assert_eq!(pho_item.unit_price_cents, 50_000);
    }

    #[sqlx::test]
    async fn create_rolls_back_fully_when_one_product_is_invalid(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let pho_id = seed_product(&pool, "Phở bò", 50_000).await;

        let result = create(
            &pool,
            customer_id,
            &[
                NewOrderItem {
                    product_id: pho_id,
                    quantity: 1,
                },
                NewOrderItem {
                    product_id: Uuid::new_v4(),
                    quantity: 1,
                },
            ],
        )
        .await;

        assert!(result.is_err());

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM orders WHERE customer_id = $1")
            .bind(customer_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            count, 0,
            "transaction phải rollback hoàn toàn, không được sót lại order nào"
        );
    }

    #[sqlx::test]
    async fn create_records_initial_order_event(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let (from_status, to_status): (Option<String>, String) =
            sqlx::query_as("SELECT from_status, to_status FROM order_events WHERE order_id = $1")
                .bind(order.id)
                .fetch_one(&pool)
                .await
                .unwrap();

        assert_eq!(from_status, None);
        assert_eq!(to_status, "pending");
    }
    #[sqlx::test]
    async fn create_or_get_by_idempotency_key_creates_new_order_on_first_call(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let key = Uuid::new_v4().to_string();

        let (order, _, created) = create_or_get_by_idempotency_key(
            &pool,
            customer_id,
            &key,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        assert!(created);
        assert_eq!(order.total_cents, 50_000);
    }

    #[sqlx::test]
    async fn create_or_get_by_idempotency_key_returns_same_order_on_retry(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let key = Uuid::new_v4().to_string();
        let items = vec![NewOrderItem {
            product_id,
            quantity: 1,
        }];

        let (first, _, first_created) =
            create_or_get_by_idempotency_key(&pool, customer_id, &key, &items)
                .await
                .unwrap();
        let (second, _, second_created) =
            create_or_get_by_idempotency_key(&pool, customer_id, &key, &items)
                .await
                .unwrap();

        assert_eq!(first.id, second.id);
        assert!(first_created);
        assert!(!second_created);

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM orders WHERE customer_id = $1")
            .bind(customer_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[sqlx::test]
    async fn create_or_get_ignores_different_items_on_retry_with_same_key(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let pho_id = seed_product(&pool, "Phở bò", 50_000).await;
        let tra_id = seed_product(&pool, "Trà đá", 10_000).await;
        let key = Uuid::new_v4().to_string();

        let (first, _, _) = create_or_get_by_idempotency_key(
            &pool,
            customer_id,
            &key,
            &[NewOrderItem {
                product_id: pho_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        // Gửi lại CÙNG key nhưng với danh sách món hoàn toàn khác
        let (second, _, second_created) = create_or_get_by_idempotency_key(
            &pool,
            customer_id,
            &key,
            &[NewOrderItem {
                product_id: tra_id,
                quantity: 5,
            }],
        )
        .await
        .unwrap();

        // Đơn trả về vẫn là đơn ĐẦU TIÊN — món mới gửi lên bị bỏ qua hoàn toàn
        assert_eq!(first.id, second.id);
        assert_eq!(second.total_cents, 50_000);
        assert!(!second_created);
    }

    #[sqlx::test]
    async fn create_or_get_handles_concurrent_requests_with_same_key(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let key = Uuid::new_v4().to_string();
        let items = vec![NewOrderItem {
            product_id,
            quantity: 1,
        }];

        let (result_a, result_b) = tokio::join!(
            create_or_get_by_idempotency_key(&pool, customer_id, &key, &items),
            create_or_get_by_idempotency_key(&pool, customer_id, &key, &items),
        );

        let (order_a, _, created_a) = result_a.unwrap();
        let (order_b, _, created_b) = result_b.unwrap();

        assert_eq!(order_a.id, order_b.id);
        assert_ne!(
            created_a, created_b,
            "đúng một trong hai lệnh gọi phải là người tạo mới"
        );

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM orders WHERE customer_id = $1")
            .bind(customer_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }
    #[sqlx::test]
    async fn find_by_id_returns_none_for_nonexistent_order(pool: PgPool) {
        assert!(find_by_id(&pool, Uuid::new_v4()).await.unwrap().is_none());
    }

    #[sqlx::test]
    async fn find_by_id_returns_order_with_items(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let (created, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 2,
            }],
        )
        .await
        .unwrap();

        let (found, items) = find_by_id(&pool, created.id).await.unwrap().unwrap();

        assert_eq!(found.id, created.id);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].quantity, 2);
    }
    #[sqlx::test]
    async fn list_for_customer_orders_by_newest_first(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let (first, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();
        let (second, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let page = list_for_customer(&pool, customer_id, None, 10)
            .await
            .unwrap();

        assert_eq!(page.len(), 2);
        assert_eq!(page[0].id, second.id, "đơn mới nhất phải đứng đầu");
        assert_eq!(page[1].id, first.id);
    }

    #[sqlx::test]
    async fn list_for_customer_paginates_without_gaps_or_duplicates(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let mut created_ids = Vec::new();
        for _ in 0..5 {
            let (order, _) = create(
                &pool,
                customer_id,
                &[NewOrderItem {
                    product_id,
                    quantity: 1,
                }],
            )
            .await
            .unwrap();
            created_ids.push(order.id);
        }

        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = list_for_customer(&pool, customer_id, cursor, 2)
                .await
                .unwrap();
            if page.is_empty() {
                break;
            }
            for order in &page {
                seen.push(order.id);
            }
            let last = page.last().unwrap();
            cursor = Some((last.created_at, last.id));
        }

        seen.sort();
        let mut expected = created_ids.clone();
        expected.sort();
        assert_eq!(
            seen, expected,
            "phân trang hết toàn bộ phải thu được đúng và đủ, không thiếu không thừa"
        );
    }

    #[sqlx::test]
    async fn new_order_inserted_mid_pagination_does_not_disturb_existing_cursor(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let (order1, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();
        let (order2, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        // Trang 1: lấy đơn mới nhất (order2)
        let page1 = list_for_customer(&pool, customer_id, None, 1)
            .await
            .unwrap();
        assert_eq!(page1[0].id, order2.id);
        let cursor = (page1[0].created_at, page1[0].id);

        // MỘT ĐƠN MỚI xuất hiện NGAY LÚC NÀY, trước khi khách xin trang 2
        let (order3, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        // Trang 2: phải là order1 — KHÔNG lặp lại order2, KHÔNG nhảy vào order3
        let page2 = list_for_customer(&pool, customer_id, Some(cursor), 1)
            .await
            .unwrap();

        assert_eq!(page2.len(), 1);
        assert_eq!(page2[0].id, order1.id);
        assert_ne!(page2[0].id, order3.id);
    }

    #[sqlx::test]
    async fn update_status_succeeds_for_valid_transition(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await; // profiles không phân biệt vai trò ở tầng DB
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let updated = update_status(&pool, order.id, OrderStatus::Confirmed, merchant_id)
            .await
            .unwrap();

        assert_eq!(updated.status, OrderStatus::Confirmed);
    }

    #[sqlx::test]
    async fn update_status_rejects_invalid_transition(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let result = update_status(&pool, order.id, OrderStatus::Delivering, merchant_id).await;

        assert!(matches!(result, Err(AppError::InvalidTransition(_))));

        let status: OrderStatus = sqlx::query_scalar("SELECT status FROM orders WHERE id = $1")
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            status,
            OrderStatus::Pending,
            "transaction phải rollback, trạng thái không được đổi"
        );
    }

    #[sqlx::test]
    async fn update_status_returns_not_found_for_missing_order(pool: PgPool) {
        // Không cần seed profile cho merchant_id ở đây: lookup order thất bại
        // và hàm return sớm TRƯỚC khi chạm tới INSERT order_events — actor_id không bao giờ được dùng.
        let merchant_id = Uuid::new_v4();
        let result =
            update_status(&pool, Uuid::new_v4(), OrderStatus::Confirmed, merchant_id).await;
        assert!(matches!(result, Err(AppError::NotFound(_))));
    }

    #[sqlx::test]
    async fn update_status_records_order_event_with_actor(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        update_status(&pool, order.id, OrderStatus::Confirmed, merchant_id)
            .await
            .unwrap();

        let (from_status, to_status, actor_id): (Option<String>, String, Option<Uuid>) =
            sqlx::query_as(
                "SELECT from_status, to_status, actor_id FROM order_events
         WHERE order_id = $1 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();

        assert_eq!(from_status, Some("pending".to_string()));
        assert_eq!(to_status, "confirmed");
        assert_eq!(actor_id, Some(merchant_id));
    }

    #[sqlx::test]
    async fn concurrent_conflicting_transitions_are_serialized_safely(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();
        update_status(&pool, order.id, OrderStatus::Confirmed, merchant_id)
            .await
            .unwrap();

        let (result_a, result_b) = tokio::join!(
            update_status(&pool, order.id, OrderStatus::Preparing, merchant_id),
            update_status(&pool, order.id, OrderStatus::Cancelled, merchant_id),
        );

        let success_count = [result_a.is_ok(), result_b.is_ok()]
            .iter()
            .filter(|&&ok| ok)
            .count();
        assert_eq!(
            success_count, 1,
            "đúng một trong hai request phải thành công"
        );

        if let Err(e) = &result_a {
            assert!(matches!(e, AppError::InvalidTransition(_)));
        }
        if let Err(e) = &result_b {
            assert!(matches!(e, AppError::InvalidTransition(_)));
        }

        let final_status: OrderStatus =
            sqlx::query_scalar("SELECT status FROM orders WHERE id = $1")
                .bind(order.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(matches!(
            final_status,
            OrderStatus::Preparing | OrderStatus::Cancelled
        ));
    }
    async fn fetch_latest_outbox_event(
        pool: &PgPool,
        aggregate_id: Uuid,
    ) -> (String, serde_json::Value) {
        sqlx::query_as(
        "SELECT event_type, payload FROM outbox WHERE aggregate_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(aggregate_id)
    .fetch_one(pool)
    .await
    .unwrap()
    }

    #[sqlx::test]
    async fn create_writes_order_created_outbox_event(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;

        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 2,
            }],
        )
        .await
        .unwrap();

        let (event_type, payload) = fetch_latest_outbox_event(&pool, order.id).await;

        assert_eq!(event_type, "order.created");
        assert_eq!(payload["order_id"], order.id.to_string());
        assert_eq!(payload["customer_id"], customer_id.to_string());
        assert_eq!(payload["status"], "pending");
        assert_eq!(payload["total_cents"], 100_000);
    }

    #[sqlx::test]
    async fn update_status_writes_status_changed_outbox_event(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        update_status(&pool, order.id, OrderStatus::Confirmed, merchant_id)
            .await
            .unwrap();

        let (event_type, payload) = fetch_latest_outbox_event(&pool, order.id).await;

        assert_eq!(event_type, "order.status_changed");
        assert_eq!(payload["from_status"], "pending");
        assert_eq!(payload["to_status"], "confirmed");
        assert_eq!(payload["customer_id"], customer_id.to_string());
    }

    #[sqlx::test]
    async fn outbox_events_start_unprocessed(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let processed_at: Option<chrono::DateTime<Utc>> =
            sqlx::query_scalar("SELECT processed_at FROM outbox WHERE aggregate_id = $1")
                .bind(order.id)
                .fetch_one(&pool)
                .await
                .unwrap();

        assert!(
            processed_at.is_none(),
            "outbox event mới phải chưa xử lý, để worker Phase 7 nhặt được"
        );
    }

    #[sqlx::test]
    async fn create_rolls_back_outbox_event_too_when_one_product_is_invalid(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let pho_id = seed_product(&pool, "Phở bò", 50_000).await;

        let result = create(
            &pool,
            customer_id,
            &[
                NewOrderItem {
                    product_id: pho_id,
                    quantity: 1,
                },
                NewOrderItem {
                    product_id: Uuid::new_v4(),
                    quantity: 1,
                },
            ],
        )
        .await;
        assert!(result.is_err());

        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM outbox WHERE event_type = 'order.created'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            count, 0,
            "outbox cũng phải rollback cùng order, không được sót dòng mồ côi"
        );
    }
    #[sqlx::test]
    async fn cancel_by_customer_succeeds_for_pending_order(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let cancelled = cancel_by_customer(&pool, order.id, customer_id)
            .await
            .unwrap();

        assert_eq!(cancelled.status, OrderStatus::Cancelled);
    }

    #[sqlx::test]
    async fn cancel_by_customer_succeeds_for_confirmed_order(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();
        update_status(&pool, order.id, OrderStatus::Confirmed, merchant_id)
            .await
            .unwrap();

        let cancelled = cancel_by_customer(&pool, order.id, customer_id)
            .await
            .unwrap();

        assert_eq!(cancelled.status, OrderStatus::Cancelled);
    }

    #[sqlx::test]
    async fn cancel_by_customer_rejects_non_owner(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let stranger_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        let result = cancel_by_customer(&pool, order.id, stranger_id).await;

        assert!(matches!(result, Err(AppError::NotFound(_))));

        let status: OrderStatus = sqlx::query_scalar("SELECT status FROM orders WHERE id = $1")
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            status,
            OrderStatus::Pending,
            "đơn không được đổi trạng thái khi bị từ chối"
        );
    }

    #[sqlx::test]
    async fn cancel_by_customer_rejects_already_preparing_order(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let merchant_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();
        update_status(&pool, order.id, OrderStatus::Confirmed, merchant_id)
            .await
            .unwrap();
        update_status(&pool, order.id, OrderStatus::Preparing, merchant_id)
            .await
            .unwrap();

        let result = cancel_by_customer(&pool, order.id, customer_id).await;

        assert!(matches!(result, Err(AppError::InvalidTransition(_))));
    }

    #[sqlx::test]
    async fn cancel_by_customer_returns_not_found_for_missing_order(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let result = cancel_by_customer(&pool, Uuid::new_v4(), customer_id).await;
        assert!(matches!(result, Err(AppError::NotFound(_))));
    }

    #[sqlx::test]
    async fn cancel_by_customer_writes_outbox_event_with_customer_as_actor(pool: PgPool) {
        let customer_id = seed_customer(&pool).await;
        let product_id = seed_product(&pool, "Phở bò", 50_000).await;
        let (order, _) = create(
            &pool,
            customer_id,
            &[NewOrderItem {
                product_id,
                quantity: 1,
            }],
        )
        .await
        .unwrap();

        cancel_by_customer(&pool, order.id, customer_id)
            .await
            .unwrap();

        let (from_status, to_status, actor_id): (Option<String>, String, Option<Uuid>) =
            sqlx::query_as(
                "SELECT from_status, to_status, actor_id FROM order_events
         WHERE order_id = $1 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();

        assert_eq!(from_status, Some("pending".to_string()));
        assert_eq!(to_status, "cancelled");
        assert_eq!(actor_id, Some(customer_id));

        let (event_type, _) = fetch_latest_outbox_event(&pool, order.id).await;
        assert_eq!(event_type, "order.status_changed");
    }
}
