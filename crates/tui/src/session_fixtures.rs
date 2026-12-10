//! Stored sessions for tests.

/// Saves `session` under `state_root` with `records` as its transcript, for test fixtures.
#[cfg(test)]
pub fn save_session_fixture(
    state_root: &std::path::Path,
    session: &smelt_core::session::Session,
    records: &[smelt_core::TranscriptBlockRecord],
) -> smelt_core::session::SessionStoreAddress {
    let storage = smelt_core::session::SessionStorage::new(state_root.to_path_buf());
    storage.save(session).expect("save session fixture");
    let address = storage.address(session.id.clone());
    write_transcript_record_suffix(&address, 0, records).expect("save transcript fixture");
    address
}

#[cfg(any(test, feature = "harness"))]
pub fn write_transcript_record_suffix(
    store: &smelt_core::session::SessionStoreAddress,
    start_record_idx: usize,
    records: &[smelt_core::TranscriptBlockRecord],
) -> Result<(), smelt_store::StoreError> {
    let records = records
        .iter()
        .enumerate()
        .map(|(offset, record)| smelt_core::TranscriptBlockRecordWithId {
            block_id: smelt_core::BlockId::new((start_record_idx + offset) as u64),
            record: record.clone(),
        })
        .collect::<Vec<_>>();
    write_transcript_record_suffix_with_ids(store, start_record_idx, &records)
}

/// Replaces stored transcript records from `start_record_idx` on, for test fixtures.
#[cfg(any(test, feature = "harness"))]
pub fn write_transcript_record_suffix_with_ids(
    store: &smelt_core::session::SessionStoreAddress,
    start_record_idx: usize,
    records: &[smelt_core::TranscriptBlockRecordWithId],
) -> Result<(), smelt_store::StoreError> {
    let state = store.reader()?.state()?;
    let rows = records
        .iter()
        .enumerate()
        .map(|(offset, record)| {
            smelt_transcript::transcript_model::transcript_block_row_with_block_idx(
                start_record_idx + offset,
                record.block_id.get(),
                &record.record,
            )
        })
        .collect::<Result<Vec<_>, smelt_store::StoreError>>()?;
    store
        .store
        .writer(&store.session_id)?
        .commit(
            &state.identity,
            &smelt_store::SessionCommit {
                metadata: state.metadata,
                transcript: Some(smelt_store::TranscriptRecordChanges::replace_from(
                    start_record_idx as u64,
                    rows,
                )),
                ..Default::default()
            },
        )
        .map(|_| ())
}
