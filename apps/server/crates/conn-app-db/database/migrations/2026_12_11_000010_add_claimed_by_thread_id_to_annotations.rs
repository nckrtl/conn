use laravel::db::Transaction;

/// The thread that holds an annotation's claim (`AnnotationRecord.claimedByThreadId`). Set by a
/// claim, cleared by complete, release and the deletion of that thread. Annotations no longer
/// queue in threads: `queued_thread_id` stays, unused, so an older server can still read the
/// table.
#[expect(
    unreachable_pub,
    reason = "laravel::db::migrations! requires pub fn migrate inside its generated private module"
)]
pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    laravel::db::query!(
        tx,
        "ALTER TABLE annotations ADD COLUMN claimed_by_thread_id TEXT"
    )
    .statement()
    .await?;
    laravel::db::query!(
        tx,
        "CREATE INDEX IF NOT EXISTS annotations_claimed_by_thread \
         ON annotations (claimed_by_thread_id)"
    )
    .statement()
    .await?;
    Ok(())
}
