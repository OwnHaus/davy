use super::*;

#[test]
fn no_field_keeps_norms() {
    // Nothing is scored, and a norm costs a byte a document, rows too.
    let (schema, _) = schema();
    for (_, entry) in schema.fields() {
        assert!(!entry.field_type().has_fieldnorms(), "{}", entry.name());
    }
}
