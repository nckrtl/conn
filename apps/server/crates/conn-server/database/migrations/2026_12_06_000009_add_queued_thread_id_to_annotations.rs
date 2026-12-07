use laravel::db::AnyTransaction;

/// The thread whose queue an annotation was last put in (`AnnotationRecord.queuedThreadId`).
/// Annotations from before stay unqueued; agents still claim them by id.
#[expect(
    unreachable_pub,
    reason = "laravel::db::migrations! requires pub fn migrate inside its generated private module"
)]
pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    laravel::db::query!(tx, "ALTER TABLE annotations ADD COLUMN queued_thread_id TEXT")
        .statement()
        .await?;
    laravel::db::query!(
        tx,
        "CREATE INDEX IF NOT EXISTS annotations_queued_thread ON annotations (queued_thread_id)"
    )
    .statement()
    .await?;
    Ok(())
}
