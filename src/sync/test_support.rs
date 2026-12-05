use evernote::note_store::NoteStoreCreateNoteResult;
use evernote::types::Note;
use thrift::protocol::{TBinaryOutputProtocol, TMessageIdentifier, TMessageType, TOutputProtocol};

/// Return the same Thrift reply that Evernote sends for a successful createNote.
pub(super) fn created_note() -> Vec<u8> {
    let mut body = Vec::new();
    let mut protocol = TBinaryOutputProtocol::new(&mut body, true);
    protocol
        .write_message_begin(&TMessageIdentifier::new(
            "createNote",
            TMessageType::Reply,
            1,
        ))
        .unwrap();
    NoteStoreCreateNoteResult {
        result_value: Some(Note {
            guid: Some("fixture-note".into()),
            ..Note::default()
        }),
        user_exception: None,
        system_exception: None,
        not_found_exception: None,
    }
    .write_to_out_protocol(&mut protocol)
    .unwrap();
    protocol.write_message_end().unwrap();
    body
}
