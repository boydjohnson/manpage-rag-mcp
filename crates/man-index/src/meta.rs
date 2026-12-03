//! SQLite: page and chunk text, flag entries, the `SEE ALSO` graph, and the
//! file fingerprints incremental reindexing depends on.
//!
//! This store answers everything that is an exact lookup rather than a ranked
//! search, and it owns the prose so nothing else has to keep a second copy.

use std::collections::HashMap;
use std::path::Path;

use man_parser::{ManFile, ManPage, Section};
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
    alias_target  TEXT
);
CREATE INDEX IF NOT EXISTS pages_name ON pages(name);
CREATE INDEX IF NOT EXISTS pages_name_section ON pages(name, section);

-- Every name a page answers to, its canonical one included.
--
-- The manual publishes one page under several names by symlink, and both
-- `man ssh` and `man slogin` are expected to work. Holding the names here
-- rather than as separate pages is what keeps `ssh(1)` findable without
-- putting four copies of strcasecmp(3) in one six-hit response. The primary
-- key enforces what `resolve` already guarantees: a name belongs to one page.
CREATE TABLE IF NOT EXISTS page_names (
    name          TEXT NOT NULL,
    section       TEXT NOT NULL,
    page_id       INTEGER NOT NULL REFERENCES pages(page_id) ON DELETE CASCADE,
    canonical     INTEGER NOT NULL,
    PRIMARY KEY (name, section)
);
CREATE INDEX IF NOT EXISTS page_names_page ON page_names(page_id);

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

CREATE TABLE IF NOT EXISTS index_meta (
    key           TEXT PRIMARY KEY,
    value         TEXT NOT NULL
);
"#;

pub struct MetaStore {
    conn: Connection,
}

impl MetaStore {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        let store = Self { conn };
        store.backfill_names()?;
        Ok(store)
    }

    /// Give every page its own name in `page_names`, for an index written
    /// before that table existed.
    ///
    /// Without this, opening an older index is silently catastrophic rather
    /// than merely stale: `CREATE TABLE IF NOT EXISTS` leaves the table
    /// empty, every lookup now joins through it, and so every page in a
    /// perfectly good index becomes unfindable. Backfilling costs one query
    /// on an index that is already current and makes the old one correct if
    /// incomplete — it has no aliases until the next forced reindex, which
    /// is the state it was already in.
    fn backfill_names(&self) -> Result<()> {
        let missing: i64 = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pages p
                             WHERE NOT EXISTS (SELECT 1 FROM page_names n
                                                WHERE n.page_id = p.page_id))",
            [],
            |row| row.get(0),
        )?;
        if missing == 0 {
            return Ok(());
        }
        tracing::info!("backfilling page_names for an index written before it existed");
        self.conn.execute(
            "INSERT OR IGNORE INTO page_names (name, section, page_id, canonical)
             SELECT name, section, page_id, 1 FROM pages",
            [],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self { conn })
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

    /// Every name recorded for `path`, canonical one included.
    ///
    /// A page's file can be byte-for-byte what it was while the set of names
    /// that reaches it changes underneath: a new symlink appears beside it, or
    /// a `.so` stub that now folds into it (DESIGN.md §3.3). The fingerprint
    /// cannot see either, because neither touches the file, so the names are
    /// compared separately and a page whose names moved is reindexed.
    pub fn names_for_path(&self, path: &str) -> Result<Vec<(String, Section)>> {
        let mut statement = self.conn.prepare(
            "SELECT n.name, n.section FROM page_names n
             JOIN pages p ON p.page_id = n.page_id
             WHERE p.path = ?1",
        )?;
        let rows = statement.query_map(params![path], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Section::new(&row.get::<_, String>(1)?),
            ))
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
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
    /// Insert a page and every name it answers to.
    ///
    /// `names` is the page's alias group; `page.id.name` must be one of them
    /// and is recorded as canonical. A page with no aliases passes a single
    /// name and costs one extra row.
    pub fn insert_page(
        transaction: &rusqlite::Transaction<'_>,
        file: &ManFile,
        page: &ManPage,
        names: &[(String, Section)],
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
                 macro_set, alias_target)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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
            ],
        )?;
        let page_id = transaction.last_insert_rowid();

        for (name, section) in names {
            let canonical = *name == page.id.name && *section == page.id.section;
            transaction.execute(
                "INSERT OR REPLACE INTO page_names (name, section, page_id, canonical)
                 VALUES (?1, ?2, ?3, ?4)",
                params![name, section.as_str(), page_id, canonical],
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

    pub fn chunks_by_id(&self, ids: &[String]) -> Result<HashMap<String, ChunkRow>> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut statement = self.conn.prepare_cached(
            "SELECT c.chunk_id, p.name, p.section, c.heading, c.body
             FROM chunks c JOIN pages p ON p.page_id = c.page_id
             WHERE c.chunk_id = ?1",
        )?;
        let mut flag_statement = self
            .conn
            .prepare_cached("SELECT flag FROM chunk_flags WHERE chunk_id = ?1 ORDER BY flag")?;

        for id in ids {
            let row = statement
                .query_row(params![id], |row| {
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

    /// Sections carrying `name`, best first: lowest numeric group wins, which
    /// puts `printf(1)` ahead of `printf(3)`.
    pub fn sections_for_name(&self, name: &str) -> Result<Vec<Section>> {
        let mut statement = self.conn.prepare(
            "SELECT p.section FROM page_names n JOIN pages p ON p.page_id = n.page_id
             WHERE n.name = ?1
             ORDER BY p.section_group IS NULL, p.section_group, p.section",
        )?;
        let rows = statement.query_map(params![name], |row| row.get::<_, String>(0))?;
        Ok(rows
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .map(Section::new)
            .collect())
    }

    /// Resolve `(name, section filter)` to one page.
    pub fn find_page(&self, name: &str, filter: Option<&SectionFilter>) -> Result<Option<PageRow>> {
        // Joined through page_names so an alias resolves: `man slogin` and
        // `man ssh` reach the same page, and the row returned carries the
        // page's canonical name rather than the name that was asked for.
        let mut statement = self.conn.prepare(
            "SELECT p.page_id, p.name, p.section, p.summary, p.title
             FROM page_names n JOIN pages p ON p.page_id = n.page_id
             WHERE n.name = ?1
             ORDER BY p.section_group IS NULL, p.section_group, p.section",
        )?;
        let rows = statement.query_map(params![name], |row| {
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

    /// Cross references out of a page, each resolved against the index.
    pub fn see_also(&self, page_id: i64) -> Result<Vec<ManRefOut>> {
        let mut statement = self.conn.prepare(
            "SELECT s.target_name, s.target_section,
                    (SELECT p.summary FROM page_names n
                       JOIN pages p ON p.page_id = n.page_id
                      WHERE n.name = s.target_name AND n.section = s.target_section
                      LIMIT 1) AS summary,
                    EXISTS (SELECT 1 FROM page_names n
                             WHERE n.name = s.target_name
                               AND n.section = s.target_section)
             FROM see_also s
             WHERE s.page_id = ?1
             ORDER BY s.target_section, s.target_name",
        )?;
        let rows = statement.query_map(params![page_id], |row| {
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
            per_section,
            embedding_model: self.get_meta("embedding_model")?,
            updated_at: self
                .get_meta("updated_at")?
                .and_then(|value| value.parse().ok()),
        })
    }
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

    /// An index written before `page_names` existed must still answer, not
    /// go blind because every lookup now joins through an empty table.
    #[test]
    fn an_index_without_the_names_table_is_backfilled_on_open() -> Result<()> {
        let mut store = MetaStore::open_in_memory()?;
        let page = man_parser::ManParser::new()
            .parse_source(
                "ssh",
                "1",
                ".Dd April 1, 2024\n.Dt SSH 1\n.Os\n.Sh NAME\n.Nm ssh\n\
                 .Nd remote login client\n.Sh DESCRIPTION\nLogs in.\n",
            )
            .expect("fixture parses");
        let file = ManFile {
            path: "/m/man1/ssh.1".into(),
            root: "/m".into(),
            name: "ssh".to_string(),
            section: Section::new("1"),
            size: 1,
            mtime: 1,
        };
        {
            let transaction = store.transaction()?;
            transaction.execute(
                "INSERT INTO files (path, root, size, mtime, indexed_at)
                 VALUES ('/m/man1/ssh.1', '/m', 1, 1, 0)",
                [],
            )?;
            MetaStore::insert_page(
                &transaction,
                &file,
                &page,
                &[("ssh".to_string(), Section::new("1"))],
                0,
            )?;
            transaction.commit()?;
        }
        assert!(store.find_page("ssh", None)?.is_some());

        // Now make it look like an index from before the table existed.
        store.conn.execute("DELETE FROM page_names", [])?;
        assert!(
            store.find_page("ssh", None)?.is_none(),
            "the join is what makes the backfill necessary"
        );

        store.backfill_names()?;
        let found = store.find_page("ssh", None)?.expect("backfilled");
        assert_eq!(found.name, "ssh");
        Ok(())
    }
}
