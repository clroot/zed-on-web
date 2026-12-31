use std::{ops::Range, sync::Arc};

use anyhow::{Context as _, Result, ensure};
use clock::{Global, Lamport, ReplicaId};
use proto::operation::Variant;
use text::{BufferId, EditOperation, FullOffset, LineEnding, Operation, UndoOperation};

/// A replacement of a UTF-8 byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range<usize>,
    pub new_text: String,
}

impl TextEdit {
    /// Returns the smallest single edit that turns one text into another, if they differ.
    pub fn between(old_text: &str, new_text: &str) -> Option<Self> {
        if old_text == new_text {
            return None;
        }
        let start = old_text
            .char_indices()
            .zip(new_text.chars())
            .find_map(|((index, old), new)| (old != new).then_some(index))
            .unwrap_or(old_text.len().min(new_text.len()));
        let (old_rest, new_rest) = (old_text.get(start..)?, new_text.get(start..)?);
        let suffix_len = old_rest
            .chars()
            .rev()
            .zip(new_rest.chars().rev())
            .take_while(|(old, new)| old == new)
            .map(|(character, _)| character.len_utf8())
            .sum::<usize>();
        Some(Self {
            range: start..old_text.len() - suffix_len,
            new_text: new_rest.get(..new_rest.len() - suffix_len)?.to_string(),
        })
    }
}

/// A replica of a buffer that lives in the remote server.
///
/// Local edits apply to the replica right away and queue up as operations, which reach the server
/// when the owner sends [`RemoteBuffer::pending_operations`].
pub struct RemoteBuffer {
    buffer: text::Buffer,
    saved_version: Global,
    saved_mtime: Option<proto::Timestamp>,
    disk_mtime: Option<proto::Timestamp>,
    pending_operations: Vec<proto::Operation>,
}

impl RemoteBuffer {
    pub fn new(state: proto::BufferState) -> Result<Self> {
        // The replica id that Zed uses for the client of a remote server.
        let mut buffer = text::Buffer::new(
            ReplicaId::REMOTE_SERVER,
            BufferId::new(state.id)?,
            state.base_text,
        );
        buffer.set_line_ending(match proto::LineEnding::try_from(state.line_ending) {
            Ok(proto::LineEnding::Windows) => LineEnding::Windows,
            Ok(proto::LineEnding::Unix) | Err(_) => LineEnding::Unix,
        });
        Ok(Self {
            buffer,
            saved_version: deserialize_version(&state.saved_version),
            disk_mtime: match state.file {
                Some(file) if !file.is_deleted => file.mtime,
                _ => state.saved_mtime,
            },
            saved_mtime: state.saved_mtime,
            pending_operations: Vec::new(),
        })
    }

    pub fn id(&self) -> u64 {
        self.buffer.remote_id().to_proto()
    }

    pub fn text(&self) -> String {
        self.buffer.text()
    }

    /// The text that is known to be on the server's disk.
    pub fn saved_text(&self) -> String {
        self.buffer
            .rope_for_version(&self.saved_version)
            .to_string()
    }

    pub fn version(&self) -> Vec<proto::VectorClockEntry> {
        serialize_version(&self.buffer.version())
    }

    /// Whether the text differs from what is known to be on the server's disk.
    pub fn is_dirty(&self) -> bool {
        self.buffer.has_edits_since(&self.saved_version)
    }

    /// Records that the given version is on disk, because it was either saved or loaded.
    pub fn did_save(
        &mut self,
        version: &[proto::VectorClockEntry],
        mtime: Option<proto::Timestamp>,
    ) {
        self.saved_version = deserialize_version(version);
        self.saved_mtime = mtime;
        // The file may have changed again since, which a later time gives away.
        let sort_key = |time: proto::Timestamp| (time.seconds, time.nanos);
        if self.disk_mtime.map(sort_key) < mtime.map(sort_key) {
            self.disk_mtime = mtime;
        }
    }

    pub fn did_update_file(&mut self, file: &proto::File) {
        if !file.is_deleted {
            self.disk_mtime = file.mtime;
        }
    }

    /// Whether something else wrote the file. The server leaves it to the client to respond to
    /// this with a `ReloadBuffers` request.
    pub fn has_changed_on_disk(&self) -> bool {
        self.disk_mtime != self.saved_mtime
    }

    /// Local edits that the server has not acknowledged, oldest first. Sending an operation more
    /// than once is harmless.
    pub fn pending_operations(&self) -> &[proto::Operation] {
        &self.pending_operations
    }

    /// Forgets the `count` oldest pending operations.
    pub fn acknowledge_operations(&mut self, count: usize) {
        self.pending_operations
            .drain(..count.min(self.pending_operations.len()));
    }

    /// Applies operations from the server, returning the edits that bring the previous text up to
    /// date when they are made one after the other.
    pub fn apply_operations(&mut self, operations: Vec<proto::Operation>) -> Result<Vec<TextEdit>> {
        let operations = operations
            .into_iter()
            .filter_map(|operation| deserialize_operation(operation).transpose())
            .collect::<Result<Vec<_>>>()?;
        let previous_version = self.buffer.version();
        self.buffer.apply_ops(operations);
        Ok(self
            .buffer
            .edits_since::<usize>(&previous_version)
            .map(|edit| TextEdit {
                range: edit.new.start..edit.new.start + edit.old.len(),
                new_text: self.buffer.text_for_range(edit.new).collect(),
            })
            .collect())
    }

    pub fn edit(&mut self, range: Range<usize>, new_text: &str) -> Result<()> {
        let rope = self.buffer.as_rope();
        ensure!(
            range.start <= range.end
                && range.end <= rope.len()
                && rope.is_char_boundary(range.start)
                && rope.is_char_boundary(range.end),
            "invalid range {range:?} in a buffer of {} bytes",
            rope.len()
        );
        if range.is_empty() && new_text.is_empty() {
            return Ok(());
        }
        let new_text = LineEnding::normalize_arc(Arc::from(new_text));
        let full_range = self.full_range(&range)?;

        // `Buffer::edit` would return the operation, but it also reads the system clock for its
        // undo history, which panics in browsers.
        let edited = self.buffer.snapshot_with_edits([(range, new_text.clone())]);
        let replica_id = self.buffer.replica_id();
        let operation = EditOperation {
            timestamp: Lamport {
                replica_id,
                value: edited.snapshot.version().get(replica_id),
            },
            version: edited.base_version.clone(),
            ranges: vec![full_range],
            new_text: vec![new_text],
        };
        self.buffer.fast_forward(edited);
        self.pending_operations
            .push(serialize_edit_operation(&operation));
        Ok(())
    }

    /// Operations address text by offsets that also count deleted text.
    fn full_range(&self, range: &Range<usize>) -> Result<Range<FullOffset>> {
        let start = range.start + self.deleted_len_before(range.start)?;
        if range.is_empty() {
            return Ok(FullOffset(start)..FullOffset(start));
        }
        // Ends right after the last character, and thus before any deleted text that follows it.
        let last_character_len = self
            .buffer
            .reversed_chars_for_range(range.clone())
            .next()
            .context("a non-empty range has a last character")?
            .len_utf8();
        let end = range.end + self.deleted_len_before(range.end - last_character_len)?;
        Ok(FullOffset(start)..FullOffset(end))
    }

    /// The buffer only exposes its deleted text as a whole. Deleting a marker at `offset` from a
    /// throwaway copy shows where in that text the offset lies.
    fn deleted_len_before(&self, offset: usize) -> Result<usize> {
        let deleted_text = self.buffer.deleted_text();
        if deleted_text.is_empty() {
            return Ok(0);
        }
        let marker = ('\u{e000}'..='\u{10fffd}')
            .find(|character| !deleted_text.contains(*character))
            .context("the deleted text uses every private character")?;
        let mut branch = self.buffer.branch();
        let edited = branch.snapshot_with_edits([(offset..offset, marker.to_string())]);
        branch.fast_forward(edited);
        let edited = branch.snapshot_with_edits([(offset..offset + marker.len_utf8(), "")]);
        edited
            .snapshot
            .deleted_text()
            .find(marker)
            .context("the marker is missing from the deleted text")
    }
}

/// Returns `None` for operations that don't affect the text.
fn deserialize_operation(operation: proto::Operation) -> Result<Option<Operation>> {
    Ok(
        match operation.variant.context("missing operation variant")? {
            Variant::Edit(edit) => {
                ensure!(
                    edit.ranges.len() == edit.new_text.len(),
                    "an edit has {} ranges but {} texts",
                    edit.ranges.len(),
                    edit.new_text.len()
                );
                Some(Operation::Edit(EditOperation {
                    timestamp: deserialize_timestamp(edit.replica_id, edit.lamport_timestamp),
                    version: deserialize_version(&edit.version),
                    ranges: edit
                        .ranges
                        .into_iter()
                        .map(|range| {
                            FullOffset(range.start as usize)..FullOffset(range.end as usize)
                        })
                        .collect(),
                    new_text: edit.new_text.into_iter().map(Arc::from).collect(),
                }))
            }
            Variant::Undo(undo) => Some(Operation::Undo(UndoOperation {
                timestamp: deserialize_timestamp(undo.replica_id, undo.lamport_timestamp),
                version: deserialize_version(&undo.version),
                counts: undo
                    .counts
                    .into_iter()
                    .map(|count| {
                        (
                            deserialize_timestamp(count.replica_id, count.lamport_timestamp),
                            count.count,
                        )
                    })
                    .collect(),
            })),
            Variant::UpdateSelections(_)
            | Variant::UpdateDiagnostics(_)
            | Variant::UpdateCompletionTriggers(_)
            | Variant::UpdateLineEnding(_) => None,
        },
    )
}

fn serialize_edit_operation(operation: &EditOperation) -> proto::Operation {
    proto::Operation {
        variant: Some(Variant::Edit(proto::operation::Edit {
            replica_id: u32::from(operation.timestamp.replica_id.as_u16()),
            lamport_timestamp: operation.timestamp.value,
            version: serialize_version(&operation.version),
            ranges: operation
                .ranges
                .iter()
                .map(|range| proto::Range {
                    start: range.start.0 as u64,
                    end: range.end.0 as u64,
                })
                .collect(),
            new_text: operation.new_text.iter().map(ToString::to_string).collect(),
        })),
    }
}

fn deserialize_timestamp(replica_id: u32, value: u32) -> Lamport {
    Lamport {
        replica_id: ReplicaId::new(replica_id as u16),
        value,
    }
}

fn deserialize_version(entries: &[proto::VectorClockEntry]) -> Global {
    let mut version = Global::new();
    for entry in entries {
        version.observe(deserialize_timestamp(entry.replica_id, entry.timestamp));
    }
    version
}

fn serialize_version(version: &Global) -> Vec<proto::VectorClockEntry> {
    version
        .iter()
        .map(|entry| proto::VectorClockEntry {
            replica_id: u32::from(entry.replica_id.as_u16()),
            timestamp: entry.value,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};

    const BUFFER_ID: u64 = 3;

    fn build_replicas(base_text: &str) -> (text::Buffer, RemoteBuffer) {
        let server = text::Buffer::new(
            ReplicaId::LOCAL,
            BufferId::new(BUFFER_ID).expect("buffer id"),
            base_text,
        );
        let client = RemoteBuffer::new(proto::BufferState {
            id: BUFFER_ID,
            base_text: base_text.into(),
            saved_version: serialize_version(&server.version()),
            ..Default::default()
        })
        .expect("remote buffer");
        (server, client)
    }

    fn send_to_server(client: &mut RemoteBuffer, server: &mut text::Buffer) {
        let operations = client.pending_operations().to_vec();
        client.acknowledge_operations(operations.len());
        server.apply_ops(operations.into_iter().map(|operation| {
            deserialize_operation(operation)
                .expect("deserialize")
                .expect("text operation")
        }));
    }

    fn serialize_operation(operation: Operation) -> proto::Operation {
        match operation {
            Operation::Edit(edit) => serialize_edit_operation(&edit),
            Operation::Undo(undo) => proto::Operation {
                variant: Some(Variant::Undo(proto::operation::Undo {
                    replica_id: u32::from(undo.timestamp.replica_id.as_u16()),
                    lamport_timestamp: undo.timestamp.value,
                    version: serialize_version(&undo.version),
                    counts: undo
                        .counts
                        .iter()
                        .map(|(edit_id, count)| proto::UndoCount {
                            replica_id: u32::from(edit_id.replica_id.as_u16()),
                            lamport_timestamp: edit_id.value,
                            count: *count,
                        })
                        .collect(),
                })),
            },
        }
    }

    #[test]
    fn test_edit_reaches_server_and_dirtiness_follows_saves() {
        let (mut server, mut client) = build_replicas("안녕 hello\n");
        assert!(!client.is_dirty());
        client.edit(6..7, " Zed ").expect("edit");
        assert_eq!(client.text(), "안녕 Zed hello\n");
        assert!(client.is_dirty());
        assert_eq!(client.saved_text(), "안녕 hello\n");

        send_to_server(&mut client, &mut server);
        assert_eq!(server.text(), client.text());
        assert_eq!(client.version(), serialize_version(&server.version()));

        client.did_save(&serialize_version(&server.version()), None);
        assert!(!client.is_dirty());
    }

    #[test]
    fn test_changes_on_disk_are_detected() {
        let (_, mut client) = build_replicas("a");
        let version = client.version();
        let time = |seconds| Some(proto::Timestamp { seconds, nanos: 0 });
        let file = |seconds| proto::File {
            mtime: time(seconds),
            ..Default::default()
        };
        assert!(!client.has_changed_on_disk());
        client.did_save(&version, time(1));
        assert!(!client.has_changed_on_disk());
        client.did_update_file(&file(2));
        assert!(client.has_changed_on_disk());
        client.did_save(&version, time(2));
        assert!(!client.has_changed_on_disk());

        client.did_update_file(&file(4));
        client.did_save(&version, time(3));
        assert!(client.has_changed_on_disk());
        client.did_save(&version, time(4));
        client.did_update_file(&proto::File {
            is_deleted: true,
            ..Default::default()
        });
        assert!(!client.has_changed_on_disk());
    }

    #[test]
    fn test_smallest_edit_between_texts() {
        assert_eq!(TextEdit::between("한글", "한글"), None);
        for (old_text, new_text, range, inserted) in [
            ("", "a", 0..0, "a"),
            ("aa", "a", 1..2, ""),
            ("a", "aa", 1..1, "a"),
            ("한글 a", "한국 a", 3..6, "국"),
            ("abcd", "aXd", 1..3, "X"),
            ("🙂", "🙃", 0..4, "🙃"),
        ] {
            let edit = TextEdit::between(old_text, new_text).expect("the texts differ");
            assert_eq!((edit.range, edit.new_text.as_str()), (range, inserted));
        }
    }

    #[test]
    fn test_invalid_ranges_are_rejected() {
        let (_, mut client) = build_replicas("한");
        assert!(client.edit(1..3, "").is_err());
        assert!(client.edit(0..4, "").is_err());
        assert_eq!(client.text(), "한");
        assert!(client.pending_operations().is_empty());
    }

    #[test]
    fn test_malformed_operations_are_rejected() {
        let (_, mut client) = build_replicas("a");
        let mismatched_edit = proto::operation::Edit {
            new_text: vec!["b".into()],
            ..Default::default()
        };
        for variant in [None, Some(Variant::Edit(mismatched_edit))] {
            assert!(
                client
                    .apply_operations(vec![proto::Operation { variant }])
                    .is_err()
            );
        }
    }

    #[test]
    fn test_replicas_converge_after_random_concurrent_edits() {
        let alphabet = ['a', 'b', '\n', '한', '🙂'];
        for seed in 0..100 {
            let mut random = StdRng::seed_from_u64(seed);
            let (mut server, mut client) = build_replicas("one 둘 three\n넷");
            let mut mirror = client.text();
            let mut to_client = Vec::new();

            for _ in 0..40 {
                let mut random_edit = |text: &str| {
                    let boundaries = text
                        .char_indices()
                        .map(|(index, _)| index)
                        .chain([text.len()])
                        .collect::<Vec<_>>();
                    let start = random.random_range(0..boundaries.len());
                    let end = random.random_range(start..boundaries.len().min(start + 4));
                    let new_text = (0..random.random_range(0..4))
                        .map(|_| alphabet[random.random_range(0..alphabet.len())])
                        .collect::<String>();
                    (boundaries[start]..boundaries[end], new_text)
                };
                let client_edit = random_edit(&client.text());
                let server_edit = random_edit(&server.text());

                match random.random_range(0..5) {
                    0 | 1 => {
                        let (range, new_text) = client_edit;
                        client.edit(range.clone(), &new_text).expect("edit");
                        mirror.replace_range(range, &new_text);
                    }
                    2 => {
                        to_client.push(serialize_operation(server.edit([server_edit])));
                    }
                    3 => {
                        if let Some((_, operation)) = server.undo() {
                            to_client.push(serialize_operation(operation));
                        }
                    }
                    _ => {
                        send_to_server(&mut client, &mut server);
                        for edit in client
                            .apply_operations(std::mem::take(&mut to_client))
                            .expect("apply")
                        {
                            mirror.replace_range(edit.range, &edit.new_text);
                        }
                    }
                }
                assert_eq!(mirror, client.text(), "seed {seed}");
            }

            send_to_server(&mut client, &mut server);
            client.apply_operations(to_client).expect("apply");
            assert_eq!(client.text(), server.text(), "seed {seed}");
        }
    }

    #[test]
    fn test_operations_match_those_of_a_local_buffer() {
        let (_, mut client) = build_replicas("abcdef");
        let mut buffer = text::Buffer::new(
            ReplicaId::REMOTE_SERVER,
            BufferId::new(BUFFER_ID).expect("buffer id"),
            "abcdef",
        );
        for (range, new_text) in [
            (1..3, "XY"),
            (3..3, "z"),
            (0..4, ""),
            (1..3, "한"),
            (0..0, "!"),
        ] {
            client.edit(range.clone(), new_text).expect("edit");
            let Operation::Edit(expected) = buffer.edit([(range, new_text)]) else {
                panic!("editing returns an edit operation");
            };
            let Some(Variant::Edit(actual)) = client
                .pending_operations()
                .last()
                .and_then(|operation| operation.variant.clone())
            else {
                panic!("editing queues an edit operation");
            };
            let ranges = |ranges: Vec<Range<FullOffset>>| {
                ranges
                    .iter()
                    .map(|range| (range.start.0 as u64, range.end.0 as u64))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                actual
                    .ranges
                    .iter()
                    .map(|range| (range.start, range.end))
                    .collect::<Vec<_>>(),
                ranges(expected.ranges)
            );
        }
        assert_eq!(client.text(), buffer.text());
    }
}
