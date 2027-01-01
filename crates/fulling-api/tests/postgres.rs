use sqlx::postgres::PgPoolOptions;
#[tokio::test]
#[ignore = "Requires isolated api213 RLS fixture described in README"]
async fn reused_connection() {
    let url = std::env::var("FULLING_TEST_DATABASE_URL").unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    fulling_api::check_runtime(&pool).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    use sqlx::Connection;
    for tenant in ["a", "b"] {
        let visible = "SELECT tenant_id FROM probe";
        assert!(
            sqlx::query_scalar::<_, String>(visible)
                .fetch_all(&mut *conn)
                .await
                .unwrap()
                .is_empty()
        );
        let mut tx = conn.begin().await.unwrap();
        sqlx::query("SELECT set_config('app.tenant_id',$1,true)")
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>(visible)
                .fetch_all(&mut *tx)
                .await
                .unwrap(),
            [tenant]
        );
        if tenant == "a" {
            tx.commit().await.unwrap()
        } else {
            tx.rollback().await.unwrap()
        }
        assert!(
            sqlx::query_scalar::<_, String>(visible)
                .fetch_all(&mut *conn)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
