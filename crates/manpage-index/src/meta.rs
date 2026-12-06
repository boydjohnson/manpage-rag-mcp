//! SQLite: page and chunk text, flag entries, the `SEE ALSO` graph, and the
//! file fingerprints incremental reindexing depends on.
//!
//! This store answers everything that is an exact lookup rather than a ranked
//! search, and it owns the prose so nothing else has to keep a second copy.

use std::collections::HashMap;
use std::path::Path;

use manpage_parser::{Environment, ManFile, ManPage, Origin, Section};
use rusqlite::{Connection, OptionalExtension, params};

use crate::Result;
use crate::query::{FlagMatch, IndexStats, ManRefOut, MatchedEntry, SectionFilter};

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS files (
    path          TEXT PRIMARY KEY,
    root          TEXT NOT NULL,
    size          INTEGER NOT NULL,
    mtime         INTEGER NOT NULL,
    indexed_at    INTEGER NOT NULL,
    -- The content of the page this file holds, and so the link from a file
    -- on disk to the page it supplies.
    --
    -- A page is keyed by its content and not by a path, because several
    -- files can hold one page and which of them represents it is an
    -- accident of root order. This is the other direction of that
    -- relation, and it is what makes a page's liveness a local question:
    -- a page is still held exactly while some file row names its content.
    -- Rewriting one root's copy of a page therefore cannot delete a page
    -- another root still supplies, which is the window DESIGN.md §10.5
    -- left open when the page row was keyed by path.
    --
    -- Written for every file that holds the page, the ones the content fold
    -- discarded included, so the answer does not depend on which copy the
    -- walk reached first. `NULL` only for a file whose bytes could not be
    -- read.
    content       TEXT
);

CREATE TABLE IF NOT EXISTS pages (
    page_id       INTEGER PRIMARY KEY,
    name          TEXT NOT NULL,
    section       TEXT NOT NULL,
    section_group INTEGER,
    title         TEXT,
    summary       TEXT,
    os            TEXT,
    date          TEXT,
    macro_set     TEXT NOT NULL,
    alias_target  TEXT,
    -- Hash of every (environment, name, section) this page was claimed as.
    --
    -- A page's bytes can be identical while the set of names reaching it
    -- changes underneath: a symlink appears beside it, a `.so` stub now
    -- folds into it, or an environment is registered that sees it. The
    -- fingerprint in `files` cannot see any of those, and claims are written
    -- only when the page is written, so without this a new alias would
    -- vanish rather than move.
    claim_digest  TEXT,
    -- `blake3` of the page's bytes: **the page's identity**, and what every
    -- `chunk_id` under it hashes.
    --
    -- This is the key. A page is a distinct piece of text that the index
    -- holds once, and the files holding it are an attribute of the disk,
    -- not of the page — `files.content` points this way, many to one.
    -- §3.4's content fold guarantees one indexed page per distinct content
    -- by looking at the whole corpus at once; the constraint here is the
    -- same guarantee enforced rather than trusted, which matters because a
    -- scoped pass sees only a slice of the corpus and has to ask the
    -- database what the fold answers in memory.
    --
    -- Keying by content rather than by path is what closes §10.5's window.
    -- When the page row was keyed by path, rewriting one root's copy
    -- deleted the row and cascaded away every environment's claim on it —
    -- including the claims of environments whose own copy of those bytes
    -- was untouched and still on disk. A row keyed by content is not
    -- something a path can take away: it survives while any file holds it.
    content       TEXT NOT NULL UNIQUE
);
CREATE INDEX IF NOT EXISTS pages_name ON pages(name);
CREATE INDEX IF NOT EXISTS pages_name_section ON pages(name, section);

CREATE TABLE IF NOT EXISTS chunks (
    chunk_id      TEXT PRIMARY KEY,
    page_id       INTEGER NOT NULL REFERENCES pages(page_id) ON DELETE CASCADE,
    ordinal       INTEGER NOT NULL,
    heading       TEXT NOT NULL,
    heading_raw   TEXT NOT NULL,
    body          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS chunks_page ON chunks(page_id, ordinal);
CREATE INDEX IF NOT EXISTS chunks_page_heading ON chunks(page_id, heading);

-- Every flag token named anywhere in a chunk, including ones mentioned in
-- prose that have no definition entry of their own. Search results report
-- these, so they must be available for a hit that arrived from the semantic
-- retriever and never touched the lexical index.
CREATE TABLE IF NOT EXISTS chunk_flags (
    chunk_id      TEXT NOT NULL REFERENCES chunks(chunk_id) ON DELETE CASCADE,
    flag          TEXT NOT NULL,
    PRIMARY KEY (chunk_id, flag)
);
CREATE INDEX IF NOT EXISTS chunk_flags_flag ON chunk_flags(flag);

CREATE TABLE IF NOT EXISTS entries (
    entry_id      TEXT PRIMARY KEY,
    chunk_id      TEXT NOT NULL REFERENCES chunks(chunk_id) ON DELETE CASCADE,
    term          TEXT NOT NULL,
    body          TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS entries_chunk ON entries(chunk_id);

CREATE TABLE IF NOT EXISTS entry_flags (
    entry_id      TEXT NOT NULL REFERENCES entries(entry_id) ON DELETE CASCADE,
    flag          TEXT NOT NULL,
    PRIMARY KEY (entry_id, flag)
);
CREATE INDEX IF NOT EXISTS entry_flags_flag ON entry_flags(flag);

CREATE TABLE IF NOT EXISTS see_also (
    page_id        INTEGER NOT NULL REFERENCES pages(page_id) ON DELETE CASCADE,
    target_name    TEXT NOT NULL,
    target_section TEXT NOT NULL,
    PRIMARY KEY (page_id, target_name, target_section)
);
CREATE INDEX IF NOT EXISTS see_also_target ON see_also(target_name, target_section);

-- A named set of manual roots, and what it inherits (DESIGN.md §10.5).
--
-- `roots` is a JSON array in resolution order. It is denormalized on purpose:
-- an environment's roots are read and written as one list, never queried
-- across, and a second table would buy nothing but a join.
CREATE TABLE IF NOT EXISTS environments (
    env_id        INTEGER PRIMARY KEY,
    name          TEXT NOT NULL UNIQUE,
    roots         TEXT NOT NULL,
    extends       TEXT,
    trusted       INTEGER NOT NULL,
    origin        TEXT NOT NULL
);

-- Which page a name resolves to, inside one environment.
--
-- This is the only table that maps a name to a page, and its primary key is
-- the whole of DESIGN.md §10.5: `(name, section)` used to identify a page,
-- and now only `(env_id, name, section)` does. Seven of this host's
-- `node(1)`s are seven pages, and which one answers depends on who asks.
--
-- Every environment's resolution is materialized, inheritance already
-- walked, rather than resolved through `extends` at query time. Walking the
-- chain would store a third of the rows, and would be wrong: a page claimed
-- by the parent is not reachable from a child that has its own page of that
-- name, so membership in the chain is not visibility, and the shadowing the
-- child applies would have to be re-derived on every lookup. Materializing
-- costs around half a million small rows on this host and makes both the
-- lookup and the visibility filter a single indexed probe.
CREATE TABLE IF NOT EXISTS claims (
    env_id        INTEGER NOT NULL REFERENCES environments(env_id) ON DELETE CASCADE,
    name          TEXT NOT NULL,
    section       TEXT NOT NULL,
    page_id       INTEGER NOT NULL REFERENCES pages(page_id) ON DELETE CASCADE,
    canonical     INTEGER NOT NULL,
    PRIMARY KEY (env_id, name, section)
);
CREATE INDEX IF NOT EXISTS claims_page ON claims(page_id);
CREATE INDEX IF NOT EXISTS claims_env_name ON claims(env_id, name);

CREATE TABLE IF NOT EXISTS index_meta (
    key           TEXT PRIMARY KEY,
    value         TEXT NOT NULL
);
"#;

/// The scheme every `chunk_id` and `entry_id` in the index was built with.
///
/// Bumping this invalidates every id, which is not a migration but a
/// rebuild: [`MetaStore::open`] refuses an index written under another
/// scheme rather than trying to adapt it. The alternative is worse than it
/// looks — the lexical and semantic stores are keyed by chunk id and are
/// told what to forget from this database, so an index whose rows were
/// dropped or rewritten in place leaves orphaned documents and vectors that
/// nothing will ever name again. Deleting the directory cannot.
///
/// `content-v1` is the move from hashing `(name, section, heading, anchor)`
/// to hashing `(content, heading, anchor)`, which is what let one page in
/// two places become one page (DESIGN.md §3.4).
pub const ID_SCHEME: &str = "content-v1";

pub struct MetaStore {
    conn: Connection,
}

impl MetaStore {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        let store = Self { conn };
        store.check_id_scheme()?;
        store.migrate()?;
        Ok(store)
    }

    /// Bring a database written under an older schema up to this one.
    ///
    /// `CREATE TABLE IF NOT EXISTS` does nothing to a table that is already
    /// there, so every change to an existing table has to be made
    /// explicitly. A migration rather than a refusal because nothing
    /// already stored is *wrong*: the ids are the same ids, and what
    /// changes is which column a row is found by.
    ///
    /// Added columns and their indexes live here rather than in `SCHEMA`
    /// because the schema batch runs first, and an index over a column the
    /// table does not have yet fails the whole batch — which is how this
    /// was found the first time: every pre-existing index stopped opening
    /// at all.
    fn migrate(&self) -> Result<()> {
        // A database still keyed the old way is the one with work to do.
        // `pages.path` is the marker, because losing it is the last step.
        let legacy = self.has_column("pages", "path")?;

        if !self.has_column("files", "content")? {
            self.conn
                .execute_batch("ALTER TABLE files ADD COLUMN content TEXT")?;
        }
        self.conn
            .execute_batch("CREATE INDEX IF NOT EXISTS files_content ON files(content)")?;

        if !legacy {
            return Ok(());
        }
        if !self.has_column("pages", "content")? {
            self.conn
                .execute_batch("ALTER TABLE pages ADD COLUMN content TEXT")?;
        }
        self.backfill_page_content()?;
        self.backfill_file_content()?;
        self.rekey_pages_by_content()
    }

    fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
            .exists(params![table, column])?)
    }

    /// Point every file row at the page it holds.
    ///
    /// Two sources, because the old schema only recorded the link for the
    /// copy that represented the page. Every other file holding those same
    /// bytes had a fingerprint and nothing else, so for those the bytes are
    /// read and hashed — which is the whole point of the column, since a
    /// page is live exactly while some file names its content, and a copy
    /// that names nothing protects nothing.
    ///
    /// A `.so` stub hashes to its own single include line, which matches no
    /// page. That is correct and not a gap: a stub holds a reference rather
    /// than the text, and a page whose text has gone should not be kept
    /// alive by a file that merely points at where it used to be.
    fn backfill_file_content(&self) -> Result<()> {
        self.conn.execute_batch(
            "UPDATE files SET content = (
                 SELECT p.content FROM pages p
                 WHERE p.path = files.path AND p.content IS NOT NULL
             )
             WHERE content IS NULL",
        )?;
        let unhashed: Vec<String> = {
            let mut statement = self
                .conn
                .prepare("SELECT path FROM files WHERE content IS NULL")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        if unhashed.is_empty() {
            return Ok(());
        }
        tracing::info!(
            files = unhashed.len(),
            "hashing the files that hold a page but did not represent it"
        );
        let transaction = self.conn.unchecked_transaction()?;
        for path in unhashed {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let content = blake3::hash(&bytes).to_hex()[..24].to_string();
            transaction.execute(
                "UPDATE files SET content = ?1 WHERE path = ?2",
                params![content, path],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Rebuild `pages` keyed by content, without a path.
    ///
    /// SQLite cannot drop a column that a constraint mentions, nor add
    /// `NOT NULL UNIQUE` to one that exists, so this is the documented
    /// rebuild: copy into a table of the right shape, swap the names, check
    /// the foreign keys. `page_id` is carried across unchanged, which is
    /// what lets `chunks`, `see_also` and `claims` keep pointing at the
    /// rows they already point at — nothing below a page is rewritten, and
    /// no vector is recomputed.
    ///
    /// Foreign keys are off for the swap, because dropping the old table
    /// while `chunks` still references it would otherwise cascade the whole
    /// index away. They go back on, and `foreign_key_check` is asked to
    /// confirm the result rather than assumed to be fine.
    ///
    /// A page whose content is still unknown after the backfill is one
    /// whose file could not be read. It is deleted, with its claims, while
    /// cascades are still live: it cannot be a key, nothing can look it up,
    /// and the next pass re-indexes it from disk if the file is readable
    /// again.
    fn rekey_pages_by_content(&self) -> Result<()> {
        let unidentified = self
            .conn
            .execute("DELETE FROM pages WHERE content IS NULL", [])?;
        if unidentified > 0 {
            tracing::warn!(
                pages = unidentified,
                "dropping pages whose bytes could not be read, so have no identity"
            );
        }
        tracing::info!("re-keying pages by content");
        self.conn.execute_batch(
            r#"
PRAGMA foreign_keys = OFF;
BEGIN;
CREATE TABLE pages_rekeyed (
    page_id       INTEGER PRIMARY KEY,
    name          TEXT NOT NULL,
    section       TEXT NOT NULL,
    section_group INTEGER,
    title         TEXT,
    summary       TEXT,
    os            TEXT,
    date          TEXT,
    macro_set     TEXT NOT NULL,
    alias_target  TEXT,
    claim_digest  TEXT,
    content       TEXT NOT NULL UNIQUE
);
INSERT INTO pages_rekeyed
    (page_id, name, section, section_group, title, summary, os, date,
     macro_set, alias_target, claim_digest, content)
SELECT page_id, name, section, section_group, title, summary, os, date,
       macro_set, alias_target, claim_digest, content
  FROM pages;
DROP TABLE pages;
ALTER TABLE pages_rekeyed RENAME TO pages;
CREATE INDEX IF NOT EXISTS pages_name ON pages(name);
CREATE INDEX IF NOT EXISTS pages_name_section ON pages(name, section);
COMMIT;
PRAGMA foreign_keys = ON;
"#,
        )?;
        let broken: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
                    row.get(0)
                })?;
        if broken > 0 {
            return Err(crate::Error::Corrupt(format!(
                "re-keying pages left {broken} dangling references"
            )));
        }
        Ok(())
    }

    /// Hash the bytes of every page whose content is not recorded.
    ///
    /// Adding the column is not enough, because the reindex skip check reads
    /// it: a page with no content recorded fails that check however unchanged
    /// its file is, so the first pass after the migration would re-chunk and
    /// **re-embed the whole corpus** — an hour on this host, to recompute
    /// values it already had.
    ///
    /// A page's content is the hash of the file at `pages.path`, which is the
    /// same file and the same hash `resolve` computes for the group, so the
    /// column can be filled without the model and without re-reading the
    /// manual's structure. Reading sixteen thousand files costs seconds, and
    /// it happens once.
    ///
    /// A file that cannot be read is left `NULL` and tried again next time.
    /// `NULL`s do not collide under the unique index, and a page whose bytes
    /// are unreadable is exactly the page a scoped reindex should refuse to
    /// reason about.
    fn backfill_page_content(&self) -> Result<()> {
        let unhashed: Vec<(i64, String)> = {
            let mut statement = self
                .conn
                .prepare("SELECT page_id, path FROM pages WHERE content IS NULL")?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        if unhashed.is_empty() {
            return Ok(());
        }
        tracing::info!(
            pages = unhashed.len(),
            "hashing page contents, once, so the next reindex can skip"
        );
        let transaction = self.conn.unchecked_transaction()?;
        for (page_id, path) in unhashed {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let content = blake3::hash(&bytes).to_hex()[..24].to_string();
            transaction.execute(
                "UPDATE pages SET content = ?1 WHERE page_id = ?2",
                params![content, page_id],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Refuse an index whose ids were built under another scheme.
    ///
    /// A fresh database has no scheme recorded and no files indexed, and is
    /// stamped here. One with files but no scheme predates the key, so its
    /// ids are the name-addressed ones; one with a different scheme is
    /// likewise unusable. Both are reported as what they are rather than
    /// silently half-answering.
    fn check_id_scheme(&self) -> Result<()> {
        let found = self.get_meta("id_scheme")?;
        match found.as_deref() {
            Some(ID_SCHEME) => Ok(()),
            None if self.is_empty()? => self.set_meta("id_scheme", ID_SCHEME),
            other => Err(crate::Error::IdScheme {
                found: other.unwrap_or("none (pre-content-addressing)").to_string(),
                expected: ID_SCHEME,
            }),
        }
    }

    fn is_empty(&self) -> Result<bool> {
        let any: i64 = self
            .conn
            .query_row("SELECT EXISTS (SELECT 1 FROM files)", [], |row| row.get(0))?;
        Ok(any == 0)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// The page already indexed under `content`, if there is one.
    ///
    /// The database's half of §3.4's content fold: in a scoped pass the
    /// byte-identical page this one would have folded into may be outside
    /// the scope entirely, indexed under a path this pass never walked.
    pub fn page_by_content(&self, content: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT page_id FROM pages WHERE content = ?1",
                params![content],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Chunk ids belonging to a page, by id rather than by path.
    pub fn chunk_ids_for_page(&self, page_id: i64) -> Result<Vec<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT chunk_id FROM chunks WHERE page_id = ?1 ORDER BY ordinal")?;
        let rows = statement.query_map(params![page_id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Claims on the page holding `content` that belong to no environment in
    /// `scope`, as `(environment name, name, section)`.
    ///
    /// What a scoped pass is *not* allowed to touch, and therefore what it
    /// has to add back before it can say what the page's whole claim set is
    /// — both for the claim digest, which covers all of it, and for the
    /// lexical index's environment labels, which a rewritten document would
    /// otherwise drop.
    pub fn claims_outside(
        &self,
        content: &str,
        scope: &[i64],
    ) -> Result<Vec<(String, String, Section)>> {
        let holes = vec!["?"; scope.len()].join(",");
        let sql = format!(
            "SELECT e.name, c.name, c.section
             FROM claims c
             JOIN environments e ON e.env_id = c.env_id
             JOIN pages p ON p.page_id = c.page_id
             WHERE p.content = ?1 AND c.env_id NOT IN ({holes})"
        );
        let mut statement = self.conn.prepare(&sql)?;
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(content.to_string())];
        values.extend(
            scope
                .iter()
                .map(|id| Box::new(*id) as Box<dyn rusqlite::ToSql>),
        );
        let rows = statement.query_map(rusqlite::params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                Section::new(&row.get::<_, String>(2)?),
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// The claim digest recorded for whichever page holds `content`.
    ///
    /// The reindex skip check asks this rather than [`Self::claim_digest`],
    /// because a file can be indexed without having a page of its own: a
    /// folded copy leaves a fingerprint and no `pages` row, so looking the
    /// digest up by its path would find nothing and the file would be
    /// re-read on every pass. The content hash is the page's identity and
    /// is the right key for a question about the page.
    pub fn claim_digest_of_content(&self, content: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT claim_digest FROM pages WHERE content = ?1",
                params![content],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Replace one page's claims for the environments in `scope`, leaving
    /// every other environment's alone.
    ///
    /// The write a scoped pass does in place of inserting a page: the page
    /// row already exists — this pass found a byte-identical copy of a page
    /// another environment supplied, or walked a root it shares with one —
    /// and re-inserting it would cascade every other environment's claims
    /// away as a side effect of recording this one's.
    pub fn replace_claims(
        transaction: &rusqlite::Transaction<'_>,
        page_id: i64,
        scope: &[i64],
        claims: &PageClaims<'_>,
        canonical: (&str, &Section),
    ) -> Result<()> {
        for env_id in scope {
            transaction.execute(
                "DELETE FROM claims WHERE page_id = ?1 AND env_id = ?2",
                params![page_id, env_id],
            )?;
        }
        for (env_id, name, section) in claims.rows {
            transaction.execute(
                "INSERT OR REPLACE INTO claims (env_id, name, section, page_id, canonical)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    env_id,
                    name,
                    section.as_str(),
                    page_id,
                    name == canonical.0 && section == canonical.1
                ],
            )?;
        }
        transaction.execute(
            "UPDATE pages SET claim_digest = ?1 WHERE page_id = ?2",
            params![claims.digest, page_id],
        )?;
        Ok(())
    }

    /// Record an environment, replacing one of the same name.
    ///
    /// Upserted rather than `INSERT OR REPLACE`d, because the claims
    /// reference `env_id` and cascade on delete: replacing the row would
    /// throw away the environment's whole resolution as a side effect of
    /// re-recording roots it probably still has.
    pub fn put_environment(&self, env: &Environment) -> Result<i64> {
        let roots = serde_json::to_string(&env.roots).expect("paths serialize");
        self.conn.execute(
            "INSERT INTO environments (name, roots, extends, trusted, origin)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET
                 roots = excluded.roots, extends = excluded.extends,
                 trusted = excluded.trusted, origin = excluded.origin",
            params![
                env.name,
                roots,
                env.extends,
                env.trusted,
                match env.origin {
                    Origin::Discovered => "discovered",
                    Origin::Registered => "registered",
                },
            ],
        )?;
        self.env_id(&env.name)?
            .ok_or_else(|| rusqlite::Error::QueryReturnedNoRows.into())
    }

    /// Every recorded environment, in the order they were first written:
    /// `host` and `system` first, since reindexing writes the discovered
    /// ones before any registered one can be resolved against them.
    pub fn environments(&self) -> Result<Vec<Environment>> {
        let mut statement = self.conn.prepare(
            "SELECT name, roots, extends, trusted, origin FROM environments ORDER BY env_id",
        )?;
        let rows = statement.query_map([], |row| {
            let roots: String = row.get(1)?;
            Ok(Environment {
                name: row.get(0)?,
                roots: serde_json::from_str(&roots).unwrap_or_default(),
                extends: row.get(2)?,
                trusted: row.get(3)?,
                origin: match row.get::<_, String>(4)?.as_str() {
                    "registered" => Origin::Registered,
                    _ => Origin::Discovered,
                },
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn env_id(&self, name: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT env_id FROM environments WHERE name = ?1",
                params![name],
                |row| row.get::<_, i64>(0),
            )
            .optional()?)
    }

    /// Drop an environment and its claims. The pages stay: another
    /// environment almost certainly claims them too, and the ones only this
    /// environment reached are now unreachable rather than gone, which the
    /// next reindex notices through their claim digests.
    pub fn forget_environment(&self, name: &str) -> Result<bool> {
        let dropped = self
            .conn
            .execute("DELETE FROM environments WHERE name = ?1", params![name])?;
        Ok(dropped > 0)
    }

    /// What fraction of the indexed pages an environment can see.
    ///
    /// The retrievers rank over every chunk in the index and the environment
    /// filter is applied to what they return, so a narrow environment has to
    /// be asked for proportionally more before the filter thins it
    /// (DESIGN.md §10.5). An empty index reports 1.0, so a first build does
    /// not divide by zero.
    pub fn claim_share(&self, env_id: i64) -> Result<f32> {
        let (claimed, total): (i64, i64) = self.conn.query_row(
            "SELECT (SELECT COUNT(DISTINCT page_id) FROM claims WHERE env_id = ?1),
                    (SELECT COUNT(*) FROM pages)",
            params![env_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if total == 0 || claimed == 0 {
            return Ok(1.0);
        }
        Ok(claimed as f32 / total as f32)
    }

    pub fn transaction(&mut self) -> Result<rusqlite::Transaction<'_>> {
        Ok(self.conn.transaction()?)
    }

    /// `(size, mtime)` previously recorded for `path`.
    pub fn fingerprint(&self, path: &str) -> Result<Option<(u64, i64)>> {
        let found = self
            .conn
            .query_row(
                "SELECT size, mtime FROM files WHERE path = ?1",
                params![path],
                |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(found)
    }

    /// Every indexed path, for detecting files that have gone away.
    pub fn indexed_paths(&self) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare("SELECT path FROM files")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// The page content a file was last recorded as holding.
    ///
    /// Read before a path is rewritten, to find the bytes it is about to
    /// stop holding. `None` for a file this index has not seen, or one
    /// whose bytes it could not read.
    pub fn file_content(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT content FROM files WHERE path = ?1",
                params![path],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// A file that still holds `content`, and the root it was found under.
    ///
    /// For a page some other path has stopped holding: this is where the
    /// bytes still are, which is both the proof the page is still real and
    /// the file to re-read if its lexical documents have to be rebuilt.
    /// The root comes too, because whether a tree is trusted decides how it
    /// is parsed.
    pub fn holder_of(&self, content: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT path, root FROM files WHERE content = ?1 LIMIT 1",
                params![content],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// Drop the claims `scope` holds on the page whose bytes are `content`.
    ///
    /// For a page some path has stopped holding. The page itself may well
    /// survive — another root's copy of those bytes is untouched — so it
    /// cannot simply be deleted, and the claims that came from the roots
    /// this pass walked are the ones that are no longer true.
    ///
    /// Mostly this deletes nothing, because a page that kept its name has
    /// already had its claim repointed by the insert: `claims` is keyed by
    /// `(env_id, name, section)`, so writing the new page over the same name
    /// takes the claim with it. It is the page that changed its *name* that
    /// needs this, which would otherwise leave the old name answered out of
    /// bytes no file says any such thing about.
    pub fn release_claims(
        transaction: &rusqlite::Transaction<'_>,
        content: &str,
        scope: &[i64],
    ) -> Result<()> {
        let mut statement = transaction.prepare(
            "DELETE FROM claims
             WHERE env_id = ?1
               AND page_id IN (SELECT page_id FROM pages WHERE content = ?2)",
        )?;
        for env_id in scope {
            statement.execute(params![env_id, content])?;
        }
        Ok(())
    }

    /// Chunk ids belonging to the page holding `content`.
    pub fn chunk_ids_for_content(&self, content: &str) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT c.chunk_id FROM chunks c
             JOIN pages p ON p.page_id = c.page_id
             WHERE p.content = ?1",
        )?;
        let rows = statement.query_map(params![content], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Record what a file is and which page it holds.
    ///
    /// Called for every file a pass accounts for, whether or not a page is
    /// inserted for it — the copy that represented the page and every copy
    /// that did not. Two things come of that. The fingerprint lets the next
    /// pass skip the file instead of reading and hashing it again to reach
    /// the same conclusion, and the content makes the file a *holder* of
    /// its page, which is what keeps the page alive when some other copy of
    /// it is rewritten (see [`Self::sweep_unheld_pages`]).
    ///
    /// `content` is the page's bytes, not the file's, and the two differ for
    /// a `.so` stub — so a stub is not passed here as a holder.
    ///
    /// Upserted rather than `INSERT OR REPLACE`d. `REPLACE` is a delete, and
    /// a delete cascades: `pages.path` used to reference this table, so
    /// refreshing the fingerprint of a file whose page was staying exactly
    /// where it was took the page with it, and the claims written against it
    /// next failed a foreign key. `pages` no longer points here at all, so
    /// that particular cascade is gone — but the shape stays, because
    /// [`Self::put_environment`] hit the identical trap and `INSERT OR
    /// REPLACE` on a row anything may come to reference is a delete waiting
    /// to be rediscovered.
    pub fn touch_file(
        transaction: &rusqlite::Transaction<'_>,
        file: &ManFile,
        content: &str,
        indexed_at: i64,
    ) -> Result<()> {
        transaction.execute(
            "INSERT INTO files (path, root, size, mtime, indexed_at, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 root = excluded.root, size = excluded.size,
                 mtime = excluded.mtime, indexed_at = excluded.indexed_at,
                 content = excluded.content",
            params![
                file.path.to_string_lossy(),
                file.root.to_string_lossy(),
                file.size as i64,
                file.mtime,
                indexed_at,
                (!content.is_empty()).then_some(content),
            ],
        )?;
        Ok(())
    }

    /// Delete every page no file on disk holds any more, and return the
    /// chunk ids that died with them.
    ///
    /// This is the whole of removal, now that a page is keyed by content.
    /// The old schema had to ask two questions — which files have gone, and
    /// which files are still here but no longer *represent* the page they
    /// did last time — and the second only existed because the page row was
    /// keyed by a path. Which copy of a duplicated page represents it is
    /// decided by root order, so searching the same roots in a different
    /// order moved the page to the other copy's path and the old row had to
    /// be found and dropped. A page keyed by content does not move when the
    /// walk reaches a different copy first, so the question is gone rather
    /// than answered.
    ///
    /// What is left is one statement: a page is live exactly while some
    /// file row names its content. Correct for a scoped pass without
    /// knowing anything about scope, because a scoped pass removes only the
    /// files under the roots it walked — every other environment's files
    /// stay, and so do the pages they hold.
    ///
    /// The chunk ids come back because the lexical and semantic stores are
    /// keyed by them and SQLite's cascade cannot reach either one.
    pub fn sweep_unheld_pages(
        transaction: &rusqlite::Transaction<'_>,
    ) -> Result<(Vec<String>, usize)> {
        const UNHELD: &str = "NOT EXISTS (SELECT 1 FROM files f WHERE f.content = p.content)";
        let orphaned = {
            let mut statement = transaction.prepare(&format!(
                "SELECT c.chunk_id FROM chunks c
                 JOIN pages p ON p.page_id = c.page_id
                 WHERE {UNHELD}"
            ))?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let dropped = transaction.execute(
            &format!(
                "DELETE FROM pages WHERE page_id IN (SELECT p.page_id FROM pages p WHERE {UNHELD})"
            ),
            [],
        )?;
        Ok((orphaned, dropped))
    }

    /// Drop a path and everything cascading from it.
    pub fn remove_path(transaction: &rusqlite::Transaction<'_>, path: &str) -> Result<()> {
        transaction.execute("DELETE FROM files WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Write a parsed page — its chunks, entries, flags and edges — and
    /// every name it answers to in the environments that can reach it.
    ///
    /// Keyed by content, so this inserts a page the index does not have and
    /// rewrites one it does; see the upsert below for why the difference
    /// matters.
    ///
    /// `page.id.name` is recorded as the canonical claim wherever it is
    /// claimed. A page no environment claims is still written: it is
    /// searchable by nothing, but it is indexed, and the next reindex will
    /// not mistake it for missing.
    pub fn write_page(
        transaction: &rusqlite::Transaction<'_>,
        file: &ManFile,
        page: &ManPage,
        scope: &[i64],
        claims: &PageClaims<'_>,
        indexed_at: i64,
    ) -> Result<()> {
        Self::touch_file(transaction, file, &page.id.content, indexed_at)?;
        // Upserted on content, because content is the page's identity and
        // this may be a page the index already has: `force` re-parses bytes
        // it has already read, and asks for the chunks and vectors to be
        // rebuilt rather than for a second row. Keeping `page_id` is what
        // lets everything hanging off the page — other environments'
        // claims above all — stay where it is.
        //
        // Re-inserting the page row instead would cascade those claims
        // away, which is the whole fault this keying exists to fix, and
        // `force` is no more entitled to do it than any other pass.
        //
        // The chunk ids a re-parse produces are the ids already there, since
        // they hash the same bytes and the same headings, so the writes
        // below land on the same rows.
        let page_id: i64 = transaction.query_row(
            "INSERT INTO pages
                (name, section, section_group, title, summary, os, date,
                 macro_set, alias_target, claim_digest, content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(content) DO UPDATE SET
                 name = excluded.name, section = excluded.section,
                 section_group = excluded.section_group, title = excluded.title,
                 summary = excluded.summary, os = excluded.os,
                 date = excluded.date, macro_set = excluded.macro_set,
                 alias_target = excluded.alias_target
             RETURNING page_id",
            params![
                page.id.name,
                page.id.section.as_str(),
                page.id.section.group().map(u32::from),
                page.title,
                page.summary,
                page.os,
                page.date,
                format!("{:?}", page.macro_set),
                page.alias_target,
                claims.digest,
                page.id.content,
            ],
            |row| row.get(0),
        )?;

        // The same write the fold does, so a page's claims mean one thing
        // however the page got here: this pass's environments replaced,
        // every other environment's left alone.
        Self::replace_claims(
            transaction,
            page_id,
            scope,
            claims,
            (&page.id.name, &page.id.section),
        )?;

        for (ordinal, chunk) in page.chunks.iter().enumerate() {
            transaction.execute(
                "INSERT OR REPLACE INTO chunks
                    (chunk_id, page_id, ordinal, heading, heading_raw, body)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    chunk.chunk_id,
                    page_id,
                    ordinal as i64,
                    chunk.heading,
                    chunk.heading_raw,
                    chunk.body,
                ],
            )?;
            for flag in &chunk.flags {
                transaction.execute(
                    "INSERT OR REPLACE INTO chunk_flags (chunk_id, flag) VALUES (?1, ?2)",
                    params![chunk.chunk_id, flag],
                )?;
            }
            for entry in &chunk.flag_entries {
                transaction.execute(
                    "INSERT OR REPLACE INTO entries (entry_id, chunk_id, term, body)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![entry.entry_id, chunk.chunk_id, entry.term, entry.body],
                )?;
                for flag in &entry.flags {
                    transaction.execute(
                        "INSERT OR REPLACE INTO entry_flags (entry_id, flag) VALUES (?1, ?2)",
                        params![entry.entry_id, flag],
                    )?;
                }
            }
        }

        for reference in &page.see_also {
            transaction.execute(
                "INSERT OR IGNORE INTO see_also (page_id, target_name, target_section)
                 VALUES (?1, ?2, ?3)",
                params![page_id, reference.name, reference.section.as_str()],
            )?;
        }
        Ok(())
    }

    /// Bodies and locations for a set of chunk ids, keyed by id.
    /// How many pages name each of `pages` in their SEE ALSO.
    ///
    /// The manual's own citation count, which is the only signal in the
    /// corpus for a page mattering more than a page that uses the same
    /// words. `nohup(1)` is cited 89 times on this host, `ls(1)` 36,
    /// `grep(1)` 19, `tail(1)` 5, and the third-party tools that keep
    /// beating them are cited not at all.
    ///
    /// Counted over `see_also` as written, so a citation of a page this host
    /// does not carry still counts towards the cited page if it arrives
    /// under an alias — `page_names` is not joined here, because a reference
    /// to `slogin(1)` is a reference to that name, and resolving it would
    /// make a page's score depend on how many of its own aliases other
    /// pages happen to use.
    pub fn indegree(&self, pages: &[(String, Section)]) -> Result<HashMap<(String, String), u32>> {
        let mut out = HashMap::with_capacity(pages.len());
        let mut statement = self.conn.prepare_cached(
            "SELECT count(*) FROM see_also WHERE target_name = ?1 AND target_section = ?2",
        )?;
        for (name, section) in pages {
            let key = (name.clone(), section.as_str().to_string());
            if out.contains_key(&key) {
                continue;
            }
            let count: u32 =
                statement.query_row(params![name, section.as_str()], |row| row.get(0))?;
            out.insert(key, count);
        }
        Ok(out)
    }

    /// Page names in an environment beginning with `prefix`.
    ///
    /// For the completion of a `name` argument. Matched on a prefix and not
    /// by the search machinery on purpose: a half-typed name is not a query,
    /// and a completion that reorders itself as a word is typed is worse
    /// than one that does not.
    ///
    /// Distinct, because one page claimed under several names in an
    /// environment is several names, while one name reaching several pages
    /// is still one thing to offer.
    pub fn complete_names(&self, env_id: i64, prefix: &str, limit: usize) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT name FROM claims
              WHERE env_id = ?1 AND name LIKE ?2 ESCAPE '\\'
              ORDER BY LENGTH(name), name
              LIMIT ?3",
        )?;
        let rows = statement.query_map(
            params![env_id, format!("{}%", like_prefix(prefix)), limit as i64],
            |row| row.get::<_, String>(0),
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Headings of the pages an environment claims under `name`.
    ///
    /// Several pages can answer to one name, and their headings are offered
    /// together: the caller is completing a heading, not choosing a page,
    /// and `get_man_section` resolves the name the same way afterwards.
    pub fn complete_headings(
        &self,
        env_id: i64,
        name: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT c.heading
               FROM chunks c
               JOIN claims cl ON cl.page_id = c.page_id
              WHERE cl.env_id = ?1 AND cl.name = ?2 AND c.heading LIKE ?3 ESCAPE '\\'
              ORDER BY c.heading
              LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![
                env_id,
                name,
                format!("{}%", like_prefix(prefix)),
                limit as i64
            ],
            |row| row.get::<_, String>(0),
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Flag tokens documented by the pages an environment claims under
    /// `name`, beginning with `prefix`.
    pub fn complete_flags(
        &self,
        env_id: i64,
        name: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT f.flag
               FROM chunk_flags f
               JOIN chunks c ON c.chunk_id = f.chunk_id
               JOIN claims cl ON cl.page_id = c.page_id
              WHERE cl.env_id = ?1 AND cl.name = ?2 AND f.flag LIKE ?3 ESCAPE '\\'
              ORDER BY LENGTH(f.flag), f.flag
              LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![
                env_id,
                name,
                format!("{}%", like_prefix(prefix)),
                limit as i64
            ],
            |row| row.get::<_, String>(0),
        )?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Every chunk an environment can reach.
    ///
    /// The semantic retriever's candidate set is built from this, so it is
    /// asked for the whole reach rather than a delta — see
    /// [`crate::semantic::SemanticIndex::set_environment`]. Distinct because
    /// a page claimed under several names in one environment is still one
    /// page with one set of chunks.
    pub fn chunks_in(&self, env_id: i64) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT c.chunk_id FROM chunks c
              JOIN claims cl ON cl.page_id = c.page_id
             WHERE cl.env_id = ?1",
        )?;
        let rows = statement.query_map(params![env_id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Which of these chunks an environment can reach, in the same order.
    ///
    /// Applied to each retriever's own list *before* fusion, which is the
    /// whole point of having it separately from [`Self::chunks_by_id`]: a
    /// chunk the environment cannot reach must not occupy a rank, because
    /// RRF scores positions and a foreign chunk sitting at lexical rank 3
    /// would push the page behind it down a place it never lost on merit.
    /// Filtering after fusion gets the right set and the wrong order, and
    /// DESIGN.md §10.5 measured what that costs.
    pub fn visible_chunks(&self, env_id: i64, ids: &[String]) -> Result<Vec<bool>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM chunks c
                             JOIN claims cl ON cl.page_id = c.page_id
                            WHERE c.chunk_id = ?1 AND cl.env_id = ?2)",
        )?;
        ids.iter()
            .map(|id| Ok(statement.query_row(params![id, env_id], |row| row.get(0))?))
            .collect()
    }

    /// `env_id` drops hits whose page no claim in that environment reaches;
    /// `None` resolves against the whole index, which is what the retriever
    /// diagnostics want — filtering a retriever's own list would hide
    /// exactly what it exists to show.
    pub fn chunks_by_id(
        &self,
        ids: &[String],
        env_id: Option<i64>,
    ) -> Result<HashMap<String, ChunkRow>> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut statement = self.conn.prepare_cached(
            "SELECT c.chunk_id, p.name, p.section, c.heading, c.body
             FROM chunks c JOIN pages p ON p.page_id = c.page_id
             WHERE c.chunk_id = ?1
               AND (?2 IS NULL OR EXISTS (SELECT 1 FROM claims cl
                                           WHERE cl.env_id = ?2
                                             AND cl.page_id = p.page_id))",
        )?;
        let mut flag_statement = self
            .conn
            .prepare_cached("SELECT flag FROM chunk_flags WHERE chunk_id = ?1 ORDER BY flag")?;

        for id in ids {
            let row = statement
                .query_row(params![id, env_id], |row| {
                    Ok(ChunkRow {
                        chunk_id: row.get(0)?,
                        page_name: row.get(1)?,
                        section: Section::new(row.get::<_, String>(2)?),
                        heading: row.get(3)?,
                        body: row.get(4)?,
                        flags: Vec::new(),
                    })
                })
                .optional()?;
            if let Some(mut row) = row {
                row.flags = flag_statement
                    .query_map(params![id], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                out.insert(id.clone(), row);
            }
        }
        Ok(out)
    }

    /// Term and flag spellings for the entries a search attributed its hits
    /// to.
    ///
    /// One statement per id, prepared once, the way [`Self::chunks_by_id`]
    /// does it: the list is at most one id per hit returned, so the query
    /// count is bounded by `limit` and not by the corpus.
    ///
    /// An id with no row is left out rather than reported. It means the
    /// entry was deleted between the last commit and this search — the same
    /// race [`Self::chunks_by_id`] answers by skipping the chunk — and a
    /// hit with no attribution is the honest result, not an error: the
    /// chunk it names is still there and still the answer.
    pub fn matched_entries(&self, ids: &[String]) -> Result<HashMap<String, MatchedEntry>> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut statement = self
            .conn
            .prepare_cached("SELECT term FROM entries WHERE entry_id = ?1")?;
        let mut flag_statement = self
            .conn
            .prepare_cached("SELECT flag FROM entry_flags WHERE entry_id = ?1 ORDER BY flag")?;

        for id in ids {
            let Some(term) = statement
                .query_row(params![id], |row| row.get::<_, String>(0))
                .optional()?
            else {
                continue;
            };
            let flags = flag_statement
                .query_map(params![id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out.insert(
                id.clone(),
                MatchedEntry {
                    entry_id: id.clone(),
                    term,
                    flags,
                },
            );
        }
        Ok(out)
    }

    /// Every section this index holds, so a caller's `3` can be expanded to
    /// the sections group 3 actually has here — `3`, `3pm`, `3ssl`, `3o`,
    /// `3tcl` — rather than guessed at.
    ///
    /// A group is expanded rather than matched because the confinement it
    /// becomes is a set of keys in the retriever, and a retriever cannot be
    /// asked to evaluate `matches_group` over names it stores opaquely.
    pub fn sections(&self) -> Result<Vec<Section>> {
        let mut statement = self
            .conn
            .prepare("SELECT DISTINCT section FROM pages ORDER BY section")?;
        let sections = statement
            .query_map([], |row| Ok(Section::new(row.get::<_, String>(0)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(sections)
    }

    /// Every section, with the chunk ids of the pages in it.
    ///
    /// For [`crate::semantic::SemanticIndex::set_facets`], so the semantic
    /// half can confine a query by section instead of ranking the whole
    /// corpus and losing the answer sixty ranks down (DESIGN.md §12.4).
    /// Grouped in SQL order so the rows arrive already bucketed.
    pub fn chunks_by_section(&self) -> Result<Vec<(String, Vec<String>)>> {
        self.grouped_chunks(
            "SELECT p.section, c.chunk_id FROM chunks c \
                             JOIN pages p ON p.page_id = c.page_id \
                             ORDER BY p.section",
        )
    }

    /// Every heading, with the chunk ids carrying it.
    ///
    /// The headings are the canonical ones the parser stored, which is the
    /// spelling `manpage_parser::headings::canonicalize_query` turns a caller's
    /// wording into — so the two sides meet by equality and neither has to
    /// know how the other spells `EXIT STATUS`.
    pub fn chunks_by_heading(&self) -> Result<Vec<(String, Vec<String>)>> {
        self.grouped_chunks("SELECT heading, chunk_id FROM chunks ORDER BY heading")
    }

    /// Chunk ids bucketed by the query's first column, which must be sorted.
    fn grouped_chunks(&self, sql: &str) -> Result<Vec<(String, Vec<String>)>> {
        let mut statement = self.conn.prepare(sql)?;
        let mut rows = statement.query([])?;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        while let Some(row) = rows.next()? {
            let value: String = row.get(0)?;
            let chunk_id: String = row.get(1)?;
            match out.last_mut() {
                // Sorted, so the run of one value is contiguous; the check
                // is on the last bucket rather than a map lookup.
                Some((last, ids)) if *last == value => ids.push(chunk_id),
                _ => out.push((value, vec![chunk_id])),
            }
        }
        Ok(out)
    }

    /// Sections carrying `name` in one environment, best first: lowest
    /// numeric group wins, which puts `printf(1)` ahead of `printf(3)`.
    pub fn sections_for_name(&self, env_id: i64, name: &str) -> Result<Vec<Section>> {
        let mut statement = self.conn.prepare(
            "SELECT p.section FROM claims n JOIN pages p ON p.page_id = n.page_id
             WHERE n.env_id = ?1 AND n.name = ?2
             ORDER BY p.section_group IS NULL, p.section_group, p.section",
        )?;
        let rows = statement.query_map(params![env_id, name], |row| row.get::<_, String>(0))?;
        Ok(rows
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(Section::new)
            .collect())
    }

    /// Resolve `(name, section filter)` to one page, within one environment.
    ///
    /// Joined through `claims` so an alias resolves: `man slogin` and
    /// `man ssh` reach the same page, and the row returned carries the
    /// page's canonical name rather than the name that was asked for. The
    /// environment is what decides *which* `node(1)` a name reaches, so
    /// there is no unfiltered form of this query.
    pub fn find_page(
        &self,
        env_id: i64,
        name: &str,
        filter: Option<&SectionFilter>,
    ) -> Result<Option<PageRow>> {
        let mut statement = self.conn.prepare(
            "SELECT p.page_id, p.name, p.section, p.summary, p.title
             FROM claims n JOIN pages p ON p.page_id = n.page_id
             WHERE n.env_id = ?1 AND n.name = ?2
             ORDER BY p.section_group IS NULL, p.section_group, p.section",
        )?;
        let rows = statement.query_map(params![env_id, name], |row| {
            Ok(PageRow {
                page_id: row.get(0)?,
                name: row.get(1)?,
                section: Section::new(row.get::<_, String>(2)?),
                summary: row.get(3)?,
                title: row.get(4)?,
            })
        })?;
        for row in rows {
            let row = row?;
            if filter.is_none_or(|f| f.matches(&row.section)) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// Headings on a page, in source order.
    pub fn headings_for_page(&self, page_id: i64) -> Result<Vec<String>> {
        let mut statement = self
            .conn
            .prepare("SELECT heading FROM chunks WHERE page_id = ?1 ORDER BY ordinal")?;
        let rows = statement.query_map(params![page_id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// One heading's text.
    pub fn body_for_heading(&self, page_id: i64, heading: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT body FROM chunks WHERE page_id = ?1 AND heading = ?2 ORDER BY ordinal",
                params![page_id, heading],
                |row| row.get::<_, String>(0),
            )
            .optional()?)
    }

    /// Flag entries on a page matching `flag` exactly.
    pub fn exact_flag(&self, page_id: i64, flag: &str) -> Result<Vec<FlagMatch>> {
        self.flag_query(
            "SELECT DISTINCT e.entry_id FROM entries e
             JOIN entry_flags f ON f.entry_id = e.entry_id
             JOIN chunks c ON c.chunk_id = e.chunk_id
             WHERE c.page_id = ?1 AND f.flag = ?2",
            page_id,
            flag,
        )
    }

    /// Flags on the same page that look close to `flag`.
    ///
    /// Two rules, because they catch different mistakes and neither catches
    /// the other's. **Containment** finds the flag the caller asked for a
    /// piece of: `--strip` for `--strip-components`, `--exclude` for
    /// `--exclude-from`. **Edit distance** finds the flag the caller
    /// misspelled: `--bwlimits` for `--bwlimit`, `--stripcomponents` for
    /// `--strip-components`, `--no-pagr` for `--no-pager`.
    ///
    /// Both are floored, and both floors were measured rather than guessed
    /// — see §11.6. An unfloored containment makes every single-letter flag
    /// on the page a hit for any query containing that letter, and since
    /// containments sort first they then crowd out the answer entirely.
    ///
    /// Containment alone was the first version, and it is one-directional in
    /// a way that is easy to miss: a stored flag *containing* the query is
    /// found, a stored flag the query contains is not. So `--strip-component`
    /// worked and `--bwlimits` returned nothing — and a near-miss list that
    /// is empty exactly when the caller typed one character too many is the
    /// opposite of useful, because that is the commonest way to get a flag
    /// wrong.
    ///
    /// The candidates are one page's flags, so the distances are computed
    /// here rather than in SQL. That set is larger than it looks — §5.2's
    /// 127 is bsdtar's, not the ceiling; `g++-16` documents 3,099 — but
    /// three thousand short-string Levenshteins measure at 7.7 ms, and this
    /// only runs when nothing matched exactly.
    pub fn near_flags(&self, page_id: i64, flag: &str) -> Result<crate::query::NearFlags> {
        let bare = flag.trim_start_matches('-').to_lowercase();
        if bare.is_empty() {
            return Ok(crate::query::NearFlags::default());
        }
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT e.entry_id, f.flag FROM entries e
             JOIN entry_flags f ON f.entry_id = e.entry_id
             JOIN chunks c ON c.chunk_id = e.chunk_id
             WHERE c.page_id = ?1",
        )?;
        let candidates: Vec<(String, String)> = statement
            .query_map(params![page_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        // A containment sorts ahead of an edit at the same distance: the
        // caller who typed a piece of the flag was closer to right than the
        // one who typed it wrong.
        let allowed = edit_budget(bare.chars().count());
        // A query of one or two bare characters can satisfy neither rule,
        // and DESIGN.md §38.9 proved it rather than measuring it: the edit
        // budget is `min(n/4, 3)`, which is 0 below four characters, so only
        // distance 0 survives — and distance 0 is the exact match that
        // already failed. Containment needs three characters of agreement.
        // So `-f` on a page with 828 flags beginning `f` offered nothing,
        // and said so in a response indistinguishable from a page with
        // nothing to offer.
        //
        // §43 does not move either floor; §38.9 established that both are
        // right for what §11.6 measured them against. It gives the queries
        // the floors exclude a rule of their own: what a one-character flag
        // resembles is the flags that begin with it. Ranked shortest first,
        // because the shortest flag starting with `f` is the likeliest
        // thing a caller typing `-f` meant.
        let by_prefix = allowed == 0 && bare.chars().count() < CONTAINMENT_FLOOR;
        let mut ranked: Vec<(u8, usize, usize, String)> = Vec::new();
        for (entry_id, stored) in candidates {
            let other = stored.trim_start_matches('-').to_lowercase();
            if other.is_empty() {
                continue;
            }
            if by_prefix {
                if other.starts_with(&bare) {
                    // Distance 0 for a flag that *is* the query but for
                    // case, 1 for one that merely begins with it. The
                    // difference decides which survives a family too large
                    // to offer — see below — and it keeps a behaviour the
                    // measurement found rather than designed: `-W` on
                    // `g++-16` has no exact entry, because the page
                    // documents `-w`, and `near_flags` lowercases both
                    // sides where the exact lookup does not. So the
                    // case-insensitive rescue was already here, delivered
                    // by the distance-0 path, and §43 would have dropped
                    // it on the floor.
                    let distance = usize::from(other != bare);
                    ranked.push((0, distance, other.chars().count(), entry_id));
                }
                continue;
            }
            // Containment needs three characters of agreement. Without
            // that floor the reverse direction matches almost everything:
            // `--bwlimits` contains `b`, so rsync's `-b` is a containment
            // hit, and the single-letter flags then sort ahead of the real
            // answer and fill the list. Three characters is where a shared
            // substring stops being a coincidence.
            let contains = (other.contains(&bare) || bare.contains(&other))
                && bare.chars().count().min(other.chars().count()) >= CONTAINMENT_FLOOR;
            let distance = edit_distance(&bare, &other);
            if !contains && distance > allowed {
                continue;
            }
            ranked.push((
                u8::from(!contains),
                distance,
                other.chars().count(),
                entry_id,
            ));
        }
        ranked.sort_unstable();
        ranked.dedup_by(|a, b| a.3 == b.3);

        // Counted before anything is dropped, and this is the half of §38.9
        // that no rule change could fix: a list of eight says nothing about
        // whether it is eight of eight or eight of 828, and a caller cannot
        // tell from the list.
        let found = ranked.len();
        // A prefix list is offered only when it is the whole of what begins
        // with the query, because a sample of it is not an answer. §43.3
        // measured why: 828 of `g++-16`'s flag entries begin with `f`, and
        // they are not eight hundred flags a caller might have meant — the
        // page documents file suffixes in the same list, so the top of any
        // ranking of them is `file.F03` and `file.F90`. Eight arbitrary
        // rows out of 828 is noise wearing the shape of an answer, where
        // `near_found: 828` beside an empty list is a fact a caller can act
        // on. A resemblance list is unaffected: it is already a correction
        // rather than a menu, and the cap on it is §11.6's.
        let menu = !by_prefix || found <= NEAR_FLAGS;
        let mut out = Vec::new();
        for (_, distance, _, entry_id) in ranked.into_iter().take(NEAR_FLAGS) {
            // A flag that differs from the query only in case is a
            // correction and is always offered; the rest of a prefix family
            // is a menu and is offered only whole.
            if !menu && distance != 0 {
                continue;
            }
            if let Some(matched) = self.flag_match(&entry_id)? {
                out.push(matched);
            }
        }
        Ok(crate::query::NearFlags {
            matches: out,
            found,
            by_prefix,
        })
    }

    fn flag_query(&self, sql: &str, page_id: i64, argument: &str) -> Result<Vec<FlagMatch>> {
        let mut statement = self.conn.prepare(sql)?;
        let ids: Vec<String> = statement
            .query_map(params![page_id, argument], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut out = Vec::with_capacity(ids.len());
        for entry_id in ids {
            if let Some(found) = self.flag_match(&entry_id)? {
                out.push(found);
            }
        }
        Ok(out)
    }

    fn flag_match(&self, entry_id: &str) -> Result<Option<FlagMatch>> {
        let base = self
            .conn
            .query_row(
                "SELECT e.term, e.body, c.heading, p.name, p.section
                 FROM entries e
                 JOIN chunks c ON c.chunk_id = e.chunk_id
                 JOIN pages p ON p.page_id = c.page_id
                 WHERE e.entry_id = ?1",
                params![entry_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((term, body, heading, name, section)) = base else {
            return Ok(None);
        };

        let mut statement = self
            .conn
            .prepare("SELECT flag FROM entry_flags WHERE entry_id = ?1 ORDER BY flag")?;
        let flags: Vec<String> = statement
            .query_map(params![entry_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(Some(FlagMatch {
            entry_id: entry_id.to_string(),
            page_name: name,
            section: Section::new(section),
            heading,
            flags,
            term,
            body,
        }))
    }

    /// Cross references out of a page, each resolved within one environment.
    ///
    /// `exists_locally` is an environment's answer, not the index's: a page
    /// citing `node(1)` has one on this host, and a reader inside the
    /// `system` environment does not.
    pub fn see_also(&self, env_id: i64, page_id: i64) -> Result<Vec<ManRefOut>> {
        let mut statement = self.conn.prepare(
            "SELECT s.target_name, s.target_section,
                    (SELECT p.summary FROM claims n
                       JOIN pages p ON p.page_id = n.page_id
                      WHERE n.env_id = ?1 AND n.name = s.target_name
                        AND n.section = s.target_section
                      LIMIT 1) AS summary,
                    EXISTS (SELECT 1 FROM claims n
                             WHERE n.env_id = ?1
                               AND n.name = s.target_name
                               AND n.section = s.target_section)
             FROM see_also s
             WHERE s.page_id = ?2
             ORDER BY s.target_section, s.target_name",
        )?;
        let rows = statement.query_map(params![env_id, page_id], |row| {
            Ok(ManRefOut {
                target_name: row.get(0)?,
                target_section: Section::new(row.get::<_, String>(1)?),
                one_line_summary: row.get(2)?,
                exists_locally: row.get::<_, bool>(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO index_meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM index_meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()?)
    }

    pub fn stats(&self) -> Result<IndexStats> {
        let count = |sql: &str| -> Result<usize> {
            Ok(self.conn.query_row(sql, [], |row| row.get::<_, i64>(0))? as usize)
        };
        let mut statement = self.conn.prepare(
            "SELECT section, COUNT(*) AS n FROM pages GROUP BY section ORDER BY n DESC, section",
        )?;
        let per_section = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as usize))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        Ok(IndexStats {
            pages: count("SELECT COUNT(*) FROM pages")?,
            chunks: count("SELECT COUNT(*) FROM chunks")?,
            flag_entries: count("SELECT COUNT(*) FROM entries")?,
            see_also_edges: count("SELECT COUNT(*) FROM see_also")?,
            // Written by the reindex that last rebuilt the trees. A figure
            // that will not parse is reported as absent rather than as an
            // error: it is a diagnostic, and failing `stats` over it would
            // make the diagnostic worse than not having it.
            semantic_recall: self
                .get_meta("semantic_recall")?
                .and_then(|raw| serde_json::from_str(&raw).ok()),
            environments: count("SELECT COUNT(*) FROM environments")?,
            claims: count("SELECT COUNT(*) FROM claims")?,
            // The semantic half's own, filled in by [`crate::ManIndex`]:
            // this store has no idea how many vectors anyone wrote.
            vectors: None,
            // The lexical half's own, filled in by [`crate::ManIndex`]:
            // this store knows what is labelled, not what tantivy's schema
            // on disk turned out to allow.
            confines_lexically: false,
            per_section,
            embedding_model: self.get_meta("embedding_model")?,
            // The reranker's, likewise: a reranker is attached per process
            // and nothing about it is written to disk, so this store has
            // nothing to say about one.
            rerank_model: None,
            updated_at: self
                .get_meta("updated_at")?
                .and_then(|value| value.parse().ok()),
        })
    }
}

/// What a page is claimed as, flattened across environments.
///
/// One row per `(environment, name, section)`, which for the host's own
/// manual is around half a million rows over sixteen environments. The
/// digest covers the whole set under its environments' names, so an index
/// whose environments were renumbered does not look as though every page
/// moved.
#[derive(Clone, Copy, Debug)]
pub struct PageClaims<'a> {
    pub rows: &'a [(i64, String, Section)],
    pub digest: &'a str,
}

#[derive(Clone, Debug)]
pub struct ChunkRow {
    pub chunk_id: String,
    pub page_name: String,
    pub section: Section,
    pub heading: String,
    pub body: String,
    pub flags: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PageRow {
    pub page_id: i64,
    pub name: String,
    pub section: Section,
    pub summary: Option<String>,
    #[allow(dead_code)]
    pub title: Option<String>,
}

/// Near misses offered for one flag.
const NEAR_FLAGS: usize = 8;

/// Characters that must agree for a containment to count as a near miss.
const CONTAINMENT_FLOOR: usize = 3;

/// Edits allowed between a queried flag and one on the page.
///
/// Proportional, because a fixed budget is wrong at both ends: one edit in
/// `-x` reaches every other single-letter flag on the page, while three in
/// `--strip-components` is still obviously the same flag. A quarter of the
/// length, capped, so a short flag has to be nearly right and a long one
/// has room to be mistyped.
fn edit_budget(length: usize) -> usize {
    (length / 4).min(3)
}

/// Levenshtein distance, two rows at a time.
///
/// By hand rather than by dependency: it is called with one page's flags, in
/// the branch where nothing matched exactly, and it is fifteen lines.
fn edit_distance(left: &str, right: &str) -> usize {
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (i, from) in left.chars().enumerate() {
        current[0] = i + 1;
        for (j, to) in right.iter().enumerate() {
            let substitute = previous[j] + usize::from(from != *to);
            current[j + 1] = substitute.min(previous[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

/// Escape the wildcards SQLite's `LIKE` would otherwise read as syntax.
///
/// A page name can contain `_`, which `LIKE` treats as "any character", so
/// completing `ssh_` would offer `sshd` as well. `%` and the escape
/// character itself get the same treatment.
fn like_prefix(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len());
    for ch in prefix.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_budget_is_strict_on_short_flags_and_loose_on_long_ones() {
        // One edit in `-x` would reach every other single-letter flag on the
        // page, so a short flag has to be nearly right.
        assert_eq!(edit_budget("x".chars().count()), 0);
        assert_eq!(edit_budget("la".chars().count()), 0);
        assert_eq!(edit_budget("bwlimit".chars().count()), 1);
        assert_eq!(edit_budget("strip-components".chars().count()), 3);
        // And the cap holds, however long the flag is.
        assert_eq!(edit_budget(400), 3);
    }

    #[test]
    fn edit_distance_counts_the_mistakes_flags_actually_get() {
        assert_eq!(edit_distance("bwlimit", "bwlimit"), 0);
        // One character too many, which is the commonest way to get a flag
        // wrong and the case containment alone could not see.
        assert_eq!(edit_distance("bwlimits", "bwlimit"), 1);
        assert_eq!(edit_distance("stripcomponents", "strip-components"), 1);
        assert_eq!(edit_distance("no-pagr", "no-pager"), 1);
        // Empty on either side is the length of the other.
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("abc", ""), 3);
    }

    fn page(name: &str, summary: &str) -> ManPage {
        manpage_parser::ManParser::new()
            .parse_source(
                name,
                "1",
                &format!(
                    ".Dd April 1, 2024\n.Dt {} 1\n.Os\n.Sh NAME\n.Nm {name}\n\
                     .Nd {summary}\n.Sh DESCRIPTION\nRuns.\n",
                    name.to_uppercase()
                ),
            )
            .expect("fixture parses")
    }

    fn file(path: &str) -> ManFile {
        ManFile {
            path: path.into(),
            root: "/m".into(),
            name: "x".to_string(),
            section: Section::new("1"),
            size: 1,
            mtime: 1,
        }
    }

    fn write(
        store: &mut MetaStore,
        page: &ManPage,
        path: &str,
        claims: &[(i64, &str)],
    ) -> Result<()> {
        let rows: Vec<(i64, String, Section)> = claims
            .iter()
            .map(|(env, name)| (*env, (*name).to_string(), Section::new("1")))
            .collect();
        let transaction = store.transaction()?;
        let scope: Vec<i64> = claims.iter().map(|(env, _)| *env).collect();
        MetaStore::write_page(
            &transaction,
            &file(path),
            page,
            &scope,
            &PageClaims {
                rows: &rows,
                digest: "d",
            },
            0,
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// The whole of DESIGN.md §10.5 in one assertion: one name, two pages,
    /// and which one it is depends on who is asking. Under the old primary
    /// key the second write would have replaced the first.
    #[test]
    fn one_name_resolves_to_a_different_page_in_each_environment() -> Result<()> {
        let mut store = MetaStore::open_in_memory()?;
        let brew = store.put_environment(&Environment::registered(
            "homebrew",
            vec!["/opt/homebrew/share/man".into()],
        ))?;
        let nvm = store.put_environment(&Environment::registered(
            "node-v20",
            vec!["/n/v20/share/man".into()],
        ))?;

        write(
            &mut store,
            &page("node", "server-side JavaScript, 23.1"),
            "/opt/homebrew/share/man/man1/node.1",
            &[(brew, "node")],
        )?;
        write(
            &mut store,
            &page("node", "server-side JavaScript, 20.18"),
            "/n/v20/share/man/man1/node.1",
            &[(nvm, "node")],
        )?;

        let from_brew = store.find_page(brew, "node", None)?.expect("brew's node");
        let from_nvm = store.find_page(nvm, "node", None)?.expect("nvm's node");
        assert_ne!(from_brew.page_id, from_nvm.page_id);
        assert_eq!(
            from_brew.summary.as_deref(),
            Some("server-side JavaScript, 23.1")
        );
        assert_eq!(
            from_nvm.summary.as_deref(),
            Some("server-side JavaScript, 20.18")
        );
        Ok(())
    }

    /// A page an environment cannot reach is not found there, and is still
    /// in the index: the filter is a resolution, not a deletion.
    #[test]
    fn a_page_no_claim_reaches_is_invisible_but_indexed() -> Result<()> {
        let mut store = MetaStore::open_in_memory()?;
        let system = store.put_environment(&Environment::registered(
            "system",
            vec!["/usr/share/man".into()],
        ))?;
        let tex = store.put_environment(&Environment::registered(
            "tex",
            vec!["/Library/TeX/man".into()],
        ))?;
        let latex = page("latex", "structured document formatter");
        write(
            &mut store,
            &latex,
            "/Library/TeX/man/man1/latex.1",
            &[(tex, "latex")],
        )?;

        assert!(store.find_page(tex, "latex", None)?.is_some());
        assert!(store.find_page(system, "latex", None)?.is_none());
        assert_eq!(store.stats()?.pages, 1, "indexed either way");

        // And its chunks are reachable only through the environment that
        // claims it, which is the filter the search path applies.
        let ids: Vec<String> = latex.chunks.iter().map(|c| c.chunk_id.clone()).collect();
        assert!(!ids.is_empty());
        assert_eq!(store.chunks_by_id(&ids, Some(tex))?.len(), ids.len());
        assert!(store.chunks_by_id(&ids, Some(system))?.is_empty());
        assert_eq!(
            store.chunks_by_id(&ids, None)?.len(),
            ids.len(),
            "and unfiltered for the retriever diagnostics"
        );
        Ok(())
    }

    /// Re-recording an environment must not take its claims with it: the
    /// claims cascade on delete, so an `INSERT OR REPLACE` here would wipe
    /// a whole resolution as a side effect of writing back the same roots.
    #[test]
    fn re_recording_an_environment_keeps_its_claims() -> Result<()> {
        let mut store = MetaStore::open_in_memory()?;
        let mut env = Environment::registered("host-b", vec!["/tmp/host-b/man".into()]);
        let id = store.put_environment(&env)?;
        write(
            &mut store,
            &page("ssh", "remote login client"),
            "/tmp/host-b/man/man1/ssh.1",
            &[(id, "ssh")],
        )?;

        env.roots.push("/tmp/host-b/local/man".into());
        assert_eq!(store.put_environment(&env)?, id, "the same row");
        assert!(store.find_page(id, "ssh", None)?.is_some());
        assert_eq!(store.environments()?[0].roots.len(), 2);

        assert!(store.forget_environment("host-b")?);
        assert!(
            store.find_page(id, "ssh", None)?.is_none(),
            "claims cascade"
        );
        assert_eq!(store.stats()?.pages, 1, "the page does not");
        Ok(())
    }

    /// An index whose ids were built another way is refused, because every
    /// id in it is wrong and the two retrievers are keyed by those ids.
    #[test]
    fn an_index_of_another_id_scheme_is_refused() -> Result<()> {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("meta.db");
        {
            let mut store = MetaStore::open(&path)?;
            assert_eq!(store.get_meta("id_scheme")?.as_deref(), Some(ID_SCHEME));
            let env = store.put_environment(&Environment::registered("host", vec!["/m".into()]))?;
            write(
                &mut store,
                &page("ssh", "remote login client"),
                "/m/man1/ssh.1",
                &[(env, "ssh")],
            )?;
            store.set_meta("id_scheme", "name-v0")?;
        }
        match MetaStore::open(&path) {
            Err(crate::Error::IdScheme { found, expected }) => {
                assert_eq!(found, "name-v0");
                assert_eq!(expected, ID_SCHEME);
            }
            Err(other) => panic!("refused for the wrong reason: {other}"),
            Ok(_) => panic!("an index of another id scheme was opened"),
        }
        Ok(())
    }
}
