use std::{sync::Arc, time::Duration};

use sqlx::PgPool;

use crate::centrifugo::CentrifugoClient;

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const BATCH_SIZE: i64 = 50;

#[derive(sqlx::FromRow)]
struct OutboxRow {
    id: i64,
    payload: serde_json::Value,
    customer_id: uuid::Uuid,
}

/// Chạy vô hạn, poll bảng outbox mỗi POLL_INTERVAL. Gọi bằng tokio::spawn,
/// không trả về — lỗi từng batch được log, không làm worker chết.
pub async fn run(db: PgPool, centrifugo: Arc<CentrifugoClient>) {
    loop {
        match process_batch(&db, &centrifugo).await {
            Ok(0) => tokio::time::sleep(POLL_INTERVAL).await,
            Ok(_) => {}
            Err(e) => {
                tracing::error!("outbox worker batch failed: {e}");
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
    }
}

async fn process_batch(db: &PgPool, centrifugo: &CentrifugoClient) -> Result<usize, sqlx::Error> {
    let mut tx = db.begin().await?;

    // JOIN sang orders để lấy customer_id — outbox không tự có channel/customer_id.
    // Hiện chỉ xử lý event của order (aggregate_type = 'order'); nếu sau này outbox
    // có thêm loại aggregate khác, chỗ này cần nhánh theo aggregate_type để tính
    // channel tương ứng, không thể gộp chung logic này.
    //
    // FOR UPDATE OF o: chỉ khóa row của outbox, KHÔNG khóa row orders đang JOIN tới
    // — nếu để FOR UPDATE trần, nó khóa cả hai bảng, dễ đụng độ/deadlock với
    // lock_order() (cũng SELECT ... FOR UPDATE trên orders) ở luồng đổi trạng thái.
    let rows: Vec<OutboxRow> = sqlx::query_as(
        r#"
        SELECT o.id, o.payload, ord.customer_id
        FROM outbox o
        JOIN orders ord ON ord.id = o.aggregate_id
        WHERE o.processed_at IS NULL AND o.aggregate_type = 'order'
        ORDER BY o.id
        LIMIT $1
        FOR UPDATE OF o SKIP LOCKED
        "#,
    )
    .bind(BATCH_SIZE)
    .fetch_all(&mut *tx)
    .await?;

    let count = rows.len();

    for row in rows {
        let channel = format!("orders:customer#{}", row.customer_id);

        match centrifugo.publish(&channel, row.payload.clone()).await {
            Ok(()) => {
                sqlx::query("UPDATE outbox SET processed_at = now() WHERE id = $1")
                    .bind(row.id)
                    .execute(&mut *tx)
                    .await?;
            }
            Err(e) => {
                tracing::warn!("failed to publish outbox event {}: {e}", row.id);
            }
        }
    }
    tx.commit().await?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn insert_customer(pool: &PgPool) -> Uuid {
        let customer_id = Uuid::new_v4();
        sqlx::query("INSERT INTO profiles (id) VALUES ($1)")
            .bind(customer_id)
            .execute(pool)
            .await
            .unwrap();
        customer_id
    }

    async fn insert_order(pool: &PgPool, customer_id: Uuid) -> Uuid {
        let order_id = Uuid::new_v4();
        sqlx::query("INSERT INTO orders (id, customer_id, total_cents) VALUES ($1, $2, $3)")
            .bind(order_id)
            .bind(customer_id)
            .bind(1000_i32)
            .execute(pool)
            .await
            .unwrap();
        order_id
    }

    async fn insert_pending_event(pool: &PgPool, order_id: Uuid) {
        sqlx::query(
            "INSERT INTO outbox (aggregate_type, aggregate_id, event_type, payload)
             VALUES ('order', $1, 'status_changed', $2)",
        )
        .bind(order_id)
        .bind(serde_json::json!({"status": "confirmed"}))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn processed_count(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM outbox WHERE processed_at IS NOT NULL")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn process_batch_publishes_and_marks_processed(pool: PgPool) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/publish"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"result": {}})),
            )
            .mount(&server)
            .await;

        let centrifugo = CentrifugoClient::new_for_test(&server.uri(), "test-key");

        let customer_id = insert_customer(&pool).await;
        let order_id = insert_order(&pool, customer_id).await;
        insert_pending_event(&pool, order_id).await;

        let count = process_batch(&pool, &centrifugo).await.unwrap();

        assert_eq!(count, 1);
        assert_eq!(processed_count(&pool).await, 1);
    }

    #[sqlx::test]
    async fn process_batch_leaves_row_pending_on_centrifugo_error(pool: PgPool) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/publish"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let centrifugo = CentrifugoClient::new_for_test(&server.uri(), "test-key");

        let customer_id = insert_customer(&pool).await;
        let order_id = insert_order(&pool, customer_id).await;
        insert_pending_event(&pool, order_id).await;

        process_batch(&pool, &centrifugo).await.unwrap();

        assert_eq!(
            processed_count(&pool).await,
            0,
            "dòng lỗi phải còn pending để retry"
        );
    }

    #[sqlx::test]
    async fn process_batch_ignores_already_processed_rows(pool: PgPool) {
        let server = MockServer::start().await;
        // Không mount mock nào -> nếu code lỡ publish dòng đã xử lý, wiremock
        // trả 404 cho request không khớp, test sẽ fail đúng chỗ cần fail.

        let customer_id = insert_customer(&pool).await;
        let order_id = insert_order(&pool, customer_id).await;

        sqlx::query(
            "INSERT INTO outbox (aggregate_type, aggregate_id, event_type, payload, processed_at)
             VALUES ('order', $1, 'status_changed', $2, now())",
        )
        .bind(order_id)
        .bind(serde_json::json!({"status": "confirmed"}))
        .execute(&pool)
        .await
        .unwrap();

        let centrifugo = CentrifugoClient::new_for_test(&server.uri(), "test-key");
        let count = process_batch(&pool, &centrifugo).await.unwrap();

        assert_eq!(count, 0);
    }
}
