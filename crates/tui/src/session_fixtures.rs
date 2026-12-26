//! Saved sessions for tests.

use smelt_core::TranscriptBlockRecord;
use smelt_session::{Session, SessionStorage};
use smelt_transcript::transcript_model::BlockHistory;

/// Saves `session` with `records` as its transcript.
pub(crate) fn save_session(
    sessions: &SessionStorage,
    session: &Session,
    records: &[TranscriptBlockRecord],
) {
    let transcript = BlockHistory::from_block_records(records.to_vec());
    let mut commit = smelt_session::full_commit(session).unwrap();
    commit.transcript = Some(smelt_store::TranscriptRecordChanges::replace_from(
        0,
        transcript.stored_rows().unwrap(),
    ));
    let mut writer = sessions.store().writer(&session.id).unwrap();
    let identity = smelt_session::store_identity(session);
    writer.commit(&identity, &commit).unwrap();
}
