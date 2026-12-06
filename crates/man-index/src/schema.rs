//! The tantivy schema.
//!
//! Body text is indexed but **not stored**: SQLite is the single source of
//! truth for prose, and storing 24,000 pages twice buys nothing. Search
//! therefore returns chunk ids, and the caller fetches text for the handful of
//! hits it actually shows.

use tantivy::schema::{FAST, INDEXED, STORED, STRING, Schema, SchemaBuilder, TEXT};

/// Field handles, resolved once when the index is opened.
#[derive(Clone, Copy, Debug)]
pub struct Fields {
    /// Raw chunk id. Stored, because it is what a search result *is*.
    pub chunk_id: tantivy::schema::Field,
    /// Tokenized page name, so `git worktree` finds `git-worktree`.
    pub page_name: tantivy::schema::Field,
    /// Untokenized page name, for exact page filters.
    pub page_name_exact: tantivy::schema::Field,
    /// Untokenized section as written: `1`, `3pm`, `n`.
    pub section: tantivy::schema::Field,
    /// Numeric section group, so a filter of `3` also matches `3pm`.
    pub section_group: tantivy::schema::Field,
    /// Untokenized canonical heading.
    pub heading: tantivy::schema::Field,
    /// Multi-valued raw flag tokens, for exact `--strip-components` matching.
    pub flags: tantivy::schema::Field,
    /// Flags this chunk actually *defines*, as opposed to merely mentions.
    ///
    /// npm-install(1) names `--strip-components` in passing while explaining
    /// what it does to a tarball; bsdtar(1) documents it. Both match `flags`,
    /// so without this the two are nearly tied and the passing mention can
    /// win. Boosting the definition is what makes a flag query land on the
    /// page that answers it.
    pub entry_flags: tantivy::schema::Field,
    pub body: tantivy::schema::Field,
    pub summary: tantivy::schema::Field,
    /// Multi-valued environment names this chunk's page is claimed in
    /// (DESIGN.md §10.5), so a query can be confined inside the retriever
    /// rather than filtered after it.
    ///
    /// `None` for an index written before the field existed. A tantivy
    /// index carries its own schema, so such an index opens with the old
    /// one and would otherwise fail to resolve this field at all — and
    /// refusing to open a perfectly good index over a filter it does not
    /// need would be the worse failure. Unlabelled, it filters nothing and
    /// the claims filter in [`crate::ManIndex::search`] keeps answering
    /// correctly.
    ///
    /// Turning the clause on takes a *new directory*, not a new pass. The
    /// schema is written once, when the directory is created, so no number
    /// of reindexes — forced ones included — can add this field to an index
    /// that has none: [`fields_of`] resolves `None` every time, every
    /// document is written without the field, and such an index confines
    /// post-hoc forever. This comment used to end "the next full reindex
    /// writes the field and turns the clause on", which is false, and §53
    /// is the measurement that found it out through the identical sentence
    /// about `entry_id`.
    pub environments: Option<tantivy::schema::Field>,
    /// Which flag entry this document is, for the documents that are one.
    ///
    /// Stored and not indexed: nothing queries it, and the one thing that
    /// reads it is the hit being assembled. Empty on a chunk document,
    /// which is how a hit says the chunk itself matched rather than one of
    /// its entries.
    ///
    /// `None` for an index written before the field existed, for the reason
    /// [`Fields::environments`] gives: the schema lives in the directory,
    /// so the field cannot be added to an index in place. Such an index
    /// keeps answering and reports no matched entry — and keeps reporting
    /// none until its tantivy directory is deleted and rebuilt. A forced
    /// pass over the directory it already has rewrites every document
    /// without the field, which is what §53 measured on a live index: 113
    /// seconds, 16,292 pages updated, `matched_flag` still null.
    pub entry_id: Option<tantivy::schema::Field>,
}

/// Build the schema and its field handles.
pub fn build() -> (Schema, Fields) {
    let mut builder: SchemaBuilder = Schema::builder();

    let chunk_id = builder.add_text_field("chunk_id", STRING | STORED);
    let page_name = builder.add_text_field("page_name", TEXT);
    let page_name_exact = builder.add_text_field("page_name_exact", STRING);
    let section = builder.add_text_field("section", STRING);
    let section_group = builder.add_u64_field("section_group", INDEXED | FAST);
    let heading = builder.add_text_field("heading", STRING);
    let flags = builder.add_text_field("flags", STRING);
    let entry_flags = builder.add_text_field("entry_flags", STRING);
    let body = builder.add_text_field("body", TEXT);
    let summary = builder.add_text_field("summary", TEXT);
    let environments = builder.add_text_field("environments", STRING);
    let entry_id = builder.add_text_field("entry_id", STORED);

    let schema = builder.build();
    let fields = Fields {
        chunk_id,
        page_name,
        page_name_exact,
        section,
        section_group,
        heading,
        flags,
        entry_flags,
        body,
        summary,
        environments: Some(environments),
        entry_id: Some(entry_id),
    };
    (schema, fields)
}

/// Resolve field handles against a schema read back from disk.
pub fn fields_of(schema: &Schema) -> Result<Fields, tantivy::TantivyError> {
    Ok(Fields {
        chunk_id: schema.get_field("chunk_id")?,
        page_name: schema.get_field("page_name")?,
        page_name_exact: schema.get_field("page_name_exact")?,
        section: schema.get_field("section")?,
        section_group: schema.get_field("section_group")?,
        heading: schema.get_field("heading")?,
        flags: schema.get_field("flags")?,
        entry_flags: schema.get_field("entry_flags")?,
        body: schema.get_field("body")?,
        summary: schema.get_field("summary")?,
        environments: schema.get_field("environments").ok(),
        entry_id: schema.get_field("entry_id").ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The schema as it stood before `entry_id`, which is what an index
    /// written then still carries: a tantivy directory holds its own schema
    /// and [`Index::open`] uses the one it finds.
    fn without_entry_id() -> Schema {
        let mut builder: SchemaBuilder = Schema::builder();
        builder.add_text_field("chunk_id", STRING | STORED);
        builder.add_text_field("page_name", TEXT);
        builder.add_text_field("page_name_exact", STRING);
        builder.add_text_field("section", STRING);
        builder.add_u64_field("section_group", INDEXED | FAST);
        builder.add_text_field("heading", STRING);
        builder.add_text_field("flags", STRING);
        builder.add_text_field("entry_flags", STRING);
        builder.add_text_field("body", TEXT);
        builder.add_text_field("summary", TEXT);
        builder.add_text_field("environments", STRING);
        builder.build()
    }

    #[test]
    fn an_index_written_before_entry_id_still_resolves() {
        // Resolving has to succeed and report the field absent, not fail.
        // Refusing to open a perfectly good index over a field it does not
        // need would be the worse failure, and the absence is what makes a
        // hit from such an index report no matched entry rather than a
        // wrong one.
        let fields = fields_of(&without_entry_id()).expect("an older schema still resolves");
        assert!(fields.entry_id.is_none());
        assert!(fields.environments.is_some());
    }

    #[test]
    fn the_schema_this_version_builds_carries_both() {
        let (_, fields) = build();
        assert!(fields.entry_id.is_some());
        assert!(fields.environments.is_some());
    }
}
