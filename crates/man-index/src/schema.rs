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
    /// correctly; the next full reindex writes the field and turns the
    /// clause on.
    pub environments: Option<tantivy::schema::Field>,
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
    })
}
