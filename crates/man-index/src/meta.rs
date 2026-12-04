//! SQLite: page and chunk text, flag entries, the `SEE ALSO` graph, and the
//! file fingerprints incremental reindexing depends on.
//!
//! This store answers everything that is an exact lookup rather than a ranked
//! search, and it owns the prose so nothing else has to keep a second copy.

use std::collections::HashMap;
use std::path::Path;

use man_parser::{Environment, ManFile, ManPage, Origin, Section};
use rusqlite::{Connection, OptionalExtension, params};

use crate::Result;
use crate::query::{FlagMatch, IndexStats, ManRefOut, SectionFilter};

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS files (
    path          TEXT PRIMARY KEY,
    root          TEXT NOT NULL,
    size          INTEGER NOT NULL,
    mtime         INTEGER NOT NULL,
    indexed_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS pages (
    page_id       INTEGER PRIMARY KEY,
    path          TEXT NOT NULL UNIQUE REFERENCES files(path) ON DELETE CASCADE,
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
    claim_digest  TEXT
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
        Ok(store)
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
        Ok(Self { conn })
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

    /// The claim digest recorded for `path`, if it has one.
    ///
    /// A page's file can be byte-for-byte what it was while the set of names
    /// that reaches it changes underneath: a new symlink appears beside it, a
    /// `.so` stub now folds into it (DESIGN.md §3.3), or an environment is
    /// registered that sees it. The fingerprint in `files` cannot see any of
    /// those, because none of them touches the file, so the claims are
    /// compared separately and a page whose claims moved is reindexed.
    pub fn claim_digest(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT claim_digest FROM pages WHERE path = ?1",
                params![path],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Every indexed path, for detecting files that have gone away.
    pub fn indexed_paths(&self) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare("SELECT path FROM files")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Chunk ids belonging to a path, so the lexical index can drop them.
    pub fn chunk_ids_for_path(&self, path: &str) -> Result<Vec<String>> {
        let mut statement = self.conn.prepare(
            "SELECT c.chunk_id FROM chunks c
             JOIN pages p ON p.page_id = c.page_id
             WHERE p.path = ?1",
        )?;
        let rows = statement.query_map(params![path], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Drop a path and everything cascading from it.
    pub fn remove_path(transaction: &rusqlite::Transaction<'_>, path: &str) -> Result<()> {
        transaction.execute("DELETE FROM files WHERE path = ?1", params![path])?;
        Ok(())
    }

    /// Insert a parsed page and all of its chunks, entries, flags and edges.
    /// Insert a page, and every name it answers to in every environment
    /// that can reach it.
    ///
    /// `page.id.name` is recorded as the canonical claim wherever it is
    /// claimed. A page no environment claims is still inserted: it is
    /// searchable by nothing, but it is indexed, and the next reindex will
    /// not mistake it for missing.
    pub fn insert_page(
        transaction: &rusqlite::Transaction<'_>,
        file: &ManFile,
        page: &ManPage,
        claims: &PageClaims<'_>,
        indexed_at: i64,
    ) -> Result<()> {
        let path = file.path.to_string_lossy().to_string();
        transaction.execute(
            "INSERT OR REPLACE INTO files (path, root, size, mtime, indexed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                path,
                file.root.to_string_lossy(),
                file.size as i64,
                file.mtime,
                indexed_at
            ],
        )?;
        transaction.execute(
            "INSERT INTO pages
                (path, name, section, section_group, title, summary, os, date,
                 macro_set, alias_target, claim_digest)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                path,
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
            ],
        )?;
        let page_id = transaction.last_insert_rowid();

        for (env_id, name, section) in claims.rows {
            let canonical = *name == page.id.name && *section == page.id.section;
            transaction.execute(
                "INSERT OR REPLACE INTO claims (env_id, name, section, page_id, canonical)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![env_id, name, section.as_str(), page_id, canonical],
            )?;
        }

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
    /// Prefix and substring, which covers the spellings that actually get
    /// asked for: `--strip` for `--strip-components`, `strip-components` for
    /// the same, `-C` when the page writes `-C directory`.
    pub fn near_flags(&self, page_id: i64, flag: &str) -> Result<Vec<FlagMatch>> {
        let bare = flag.trim_start_matches('-');
        if bare.is_empty() {
            return Ok(Vec::new());
        }
        let pattern = format!("%{bare}%");
        self.flag_query(
            "SELECT DISTINCT e.entry_id FROM entries e
             JOIN entry_flags f ON f.entry_id = e.entry_id
             JOIN chunks c ON c.chunk_id = e.chunk_id
             WHERE c.page_id = ?1 AND f.flag LIKE ?2
             LIMIT 8",
            page_id,
            &pattern,
        )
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
            // The lexical half's own, filled in by [`crate::ManIndex`]:
            // this store knows what is labelled, not what tantivy's schema
            // on disk turned out to allow.
            confines_lexically: false,
            per_section,
            embedding_model: self.get_meta("embedding_model")?,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn page(name: &str, summary: &str) -> ManPage {
        man_parser::ManParser::new()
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
        MetaStore::insert_page(
            &transaction,
            &file(path),
            page,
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
