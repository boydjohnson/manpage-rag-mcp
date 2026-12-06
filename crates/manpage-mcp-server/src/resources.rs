//! Resources (DESIGN.md §7).
//!
//! `man://{section}/{name}` for a page, `man://{section}/{name}/{heading}`
//! for one of its sections, `man://index/stats` for the index's own health.
//!
//! Resources rather than more tools because these are things an agent wants
//! to *hold on to*: a URI it got from a search hit, put in its notes, and
//! read again later without spending a tool call on another lookup. The
//! tools answer questions; these name answers.
//!
//! A URI names no environment, so a read is answered from the host's own
//! manual in its own resolution order — the same thing a tool call with
//! `environment` omitted gets. That is deliberate rather than pending: a
//! URI is the thing an agent writes down and comes back to, and a URI whose
//! meaning depends on an argument beside it is not one. An environment's
//! pages are reachable through the tools, which take the name.
//!
//! The variable segments are encoded and decoded by [`manpage_parser::uri`] and
//! not here. §26.9 was two crates each spelling half of a round trip —
//! `heading.replace(' ', "_")` on the way out, `raw.replace('_', " ")` on the
//! way back — which is a round trip only for headings with no literal
//! underscore in them. One codec, read by both directions, is the same fix
//! §11.2 made for a bound and this file's own mime constants made for a
//! type: the thing that must agree is named once.
//!
//! `?max_chars=` is the one parameter a URI may carry, and it is not an
//! exception to that paragraph (DESIGN.md §24). The argument is *in* the
//! URI rather than beside it, so the string an agent wrote down still reads
//! back the same; and a budget changes how much of the named thing comes
//! back rather than which thing is named, so two reads of the same path at
//! different budgets are still reads of one resource. `environment` is
//! neither: it decides which page the path resolves to.

use manpage_index::query::{SectionFilter, SectionRequest, SectionResponse};
use rmcp::ErrorData;
use rmcp::model::{
    ListResourceTemplatesResult, ListResourcesResult, MetaObject, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
};

use crate::Index;
use crate::tools::{SECTION_CHARS_DEFAULT, SECTION_CHARS_MAX, SECTION_CHARS_MIN};

const STATS_URI: &str = "man://index/stats";

/// The mime types, named once because they are stated twice.
///
/// `resources/list` advertises a type and `resources/read` delivers one, and
/// for three resources those two disagreed: the list said `application/json`
/// and `text/markdown` while every read went out as `text/plain`, because
/// `ResourceContents::text` fills that in and nothing overrode it. §11.2's
/// lesson was a bound advertised and not applied; this was the same defect
/// wearing a type, and the fix is the same shape — one constant, read by
/// both the declaration and the thing that honours it.
const STATS_MIME: &str = "application/json";
const PAGE_MIME: &str = "text/markdown";

/// The budget a read applied, and what it cost.
///
/// In `_meta` because `resources/read` has nowhere else to put it: the result
/// is a list of contents and a content is a uri, a type and a body, so a
/// fact *about* the body has no field of its own. §18.5 is the reason it
/// needs one — truncation arrived as a parenthesis in the prose, which a
/// model reads and a program cannot branch on. The note stays, because it is
/// legible exactly where the text stops; these are for the caller that has
/// to decide whether to ask for more.
///
/// Prefixed, because an unprefixed `_meta` key is the protocol's to define
/// and a server that squats on one is a server that breaks on a spec
/// revision it had no part in.
const META_MAX_CHARS: &str = "manpage-rag/max_chars";
const META_TRUNCATED: &str = "manpage-rag/truncated";
const META_OMITTED: &str = "manpage-rag/omitted_chars";
/// The three list counts, added with §38.3's fix.
///
/// `manpage-rag/truncated` changed meaning when they arrived, in exactly the way
/// `SectionOut::truncated` did at §30.5: it used to mean a cut body and now
/// means this response stops short of the page, body or list. That is the
/// change worth stating, because §24.3 put this key here so a program could
/// branch on truncation instead of reading a parenthesis, and until §38.3 it
/// branched on the wrong thing — `truncated: false, omitted_chars: 0` beside
/// a 9,881-character read of which 34 characters were body.
///
/// `manpage-rag/omitted_chars` keeps its meaning: characters of *body*. The lists
/// are counted in entries because that is what a caller asks for again.
const META_OMITTED_HEADINGS: &str = "manpage-rag/omitted_headings";
const META_OMITTED_OTHER_SECTIONS: &str = "manpage-rag/omitted_other_sections";
const META_OMITTED_SEE_ALSO: &str = "manpage-rag/omitted_see_also";

/// The resources that exist without a page being named.
pub fn fixed_list() -> ListResourcesResult {
    let stats = Resource::new(STATS_URI, "index stats")
        .with_description(
            "Index health: pages, chunks, flag entries, environments, and \
             when it was last updated, plus `retrieval` and \
             `retrieval_reason` for what this server can search with right \
             now. `embedding_model` and `semantic_recall` describe the index \
             as it was last built and not what this process can do: a build \
             without the weights reads both of them off an index it cannot \
             search semantically, which is why `retrieval` is the field to \
             branch on (DESIGN.md §38.6, §42).",
        )
        .with_mime_type(STATS_MIME);
    ListResourcesResult::with_all_items(vec![stats])
}

/// The page and section templates.
///
/// Not a list of every page: sixteen thousand of them, times the sections
/// each one has, is not a list anybody wants delivered. The templates say
/// how to build the URI, and `search_man` hands back the ones worth reading.
pub fn templates() -> ListResourceTemplatesResult {
    let floor = crate::thousands(SECTION_CHARS_MIN);
    let ceiling = crate::thousands(SECTION_CHARS_MAX);
    let default = crate::thousands(SECTION_CHARS_DEFAULT);
    // The three numbers in both descriptions below are read from the
    // constants rather than typed, because a resource template publishes no
    // schema: for this door the prose *is* the machine-readable part, so
    // §40.5's argument for deleting a restatement does not apply here and
    // §40.6 derives it instead.
    let page = ResourceTemplate::new("man://{section}/{name}", "manual page")
        .with_description(format!(
            "A page's summary and the headings it has, e.g. man://1/tar. \
             Takes ?max_chars=N, which bounds the body and, separately, the \
             heading and cross-reference lists beside it; {default} by \
             default, clamped to {floor}..={ceiling}.",
        ))
        .with_mime_type(PAGE_MIME);
    // The first example was `man://8/mount/EXIT_STATUS` until §38.12 read it:
    // macOS's `mount(8)` documents its exit status inside `DESCRIPTION`, so
    // the URI answered `-32002` and a caller following the one worked example
    // got a not-found on its first read. It had been copied into DESIGN §7 as
    // well. `tar(1)` carries a real `EXIT STATUS`, here and in the test
    // fixture, which is what `published_examples_are_readable` now holds it
    // to — an example in a published description is a claim about this index
    // and should be checked like one.
    let heading = ResourceTemplate::new("man://{section}/{name}/{heading}", "page section")
        .with_description(format!(
            "One section of one page, e.g. man://1/tar/EXIT_STATUS. A space \
             in a heading becomes an underscore; a literal underscore, \
             percent or question mark is percent-escaped, so `EXPORT_OK` is \
             man://3pm/NetAddr::IP::Lite/EXPORT%5FOK. Takes ?max_chars=N \
             for the body budget; {default} by default, clamped to \
             {floor}..={ceiling}.",
        ))
        .with_mime_type(PAGE_MIME);
    ListResourceTemplatesResult::with_all_items(vec![page, heading])
}

/// Read one resource.
pub async fn read(index: &Index, uri: &str) -> Result<ReadResourceResponse, ErrorData> {
    let (path, query) = match uri.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (uri, None),
    };

    if path == STATS_URI {
        // Not budgeted: the index's own counts are serialized whole or not
        // at all, so a budget here would be a parameter with nothing to do.
        // Refused rather than ignored, for §19's reason — a parameter a
        // server accepts and discards is worse than one it will not take.
        if query.is_some() {
            return Err(ErrorData::invalid_params(
                format!("{STATS_URI} takes no parameters"),
                None,
            ));
        }
        return read_stats(index, uri).await;
    }

    let Some(rest) = path.strip_prefix("man://") else {
        return Err(not_found(uri));
    };
    let mut parts = rest.splitn(3, '/');
    let (Some(section), Some(name)) = (parts.next(), parts.next()) else {
        return Err(not_found(uri));
    };
    if section.is_empty() || name.is_empty() {
        return Err(not_found(uri));
    }
    // Both segments come back through the codec that wrote them. A heading
    // keeps `_` for a space, because that is what makes a URI readable in
    // the place these are most often read — a search hit an agent is about
    // to quote back — and the literal `_` that readability used to eat is
    // now `%5F`.
    let name = manpage_parser::uri::decode_name(name);
    let heading = parts.next().map(manpage_parser::uri::decode_heading);

    // After the path and not before it: the query grammar belongs to URIs
    // this server owns, so `http://example.invalid/tar?x=1` is a resource
    // that does not exist rather than a parameter that was spelled wrong.
    let max_chars = budget(query, uri)?;

    let filter: SectionFilter = section.parse().map_err(|_| not_found(uri))?;
    let request = SectionRequest {
        name: name.clone(),
        section: Some(filter),
        headings: heading.clone().into_iter().collect(),
        max_chars: Some(max_chars),
        environment: None,
    };
    // Every read here sends `environment: None`, so a failure to resolve
    // one is never the caller's: this door cannot name a manual, which makes
    // §38.2's case unambiguous where the tools have to tell it apart. It
    // takes `resource_not_found`, which §11.2 and §26.12 already have this
    // path using and which §38.10 praised it for keeping distinct.
    let found = match index.with(move |index| index.get_section(&request)).await {
        Ok(found) => found,
        Err(_) if index.is_cold().await => return Err(cold_index(uri)),
        Err(error) => return Err(error),
    };
    let Some(page) = found else {
        return Err(no_such_page(uri, &name));
    };
    // A heading that was asked for and came back empty is a URI that does
    // not name anything, not a page with nothing to say.
    if heading.is_some() && page.sections.is_empty() {
        return Err(no_such_section(uri, &page));
    }

    // The lists get the second budget `get_man_section` gives them, through
    // the same function, in the same order (§38.3). Only on the page path:
    // a heading read renders no lists, so there is no list budget to spend
    // and nothing to report omitted.
    let mut page = page;
    let omitted = match &heading {
        Some(_) => crate::tools::ListsOmitted::default(),
        None => crate::tools::fit_lists(&mut page, max_chars),
    };
    let text = match &heading {
        Some(_) => render_sections(&page),
        None => render_page(&page, omitted),
    };
    let contents = ResourceContents::text(text, uri)
        .with_mime_type(PAGE_MIME)
        .with_meta(budget_meta(&page, max_chars, omitted));
    Ok(ReadResourceResult::new(vec![contents]).into())
}

/// `?max_chars=N`, clamped to the bounds `get_man_section` publishes.
///
/// The same two numbers as the tool, taken from the same constants, because
/// the two doors reach the same text: a resource read that stopped at 20,000
/// where the tool stopped at its own default was the loosest bound in the
/// server and §18.5 counted that against it. The default is now the tool's default and
/// a caller who wants the old generosity asks for it, which is the half of
/// the complaint that was about having no say rather than about the number.
fn budget(query: Option<&str>, uri: &str) -> Result<usize, ErrorData> {
    let Some(query) = query else {
        return Ok(SECTION_CHARS_DEFAULT);
    };
    let mut asked = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').ok_or_else(|| bad_query(uri, pair))?;
        if key != "max_chars" {
            return Err(bad_query(uri, key));
        }
        let parsed: usize = value.parse().map_err(|_| bad_query(uri, pair))?;
        asked = Some(parsed.clamp(SECTION_CHARS_MIN, SECTION_CHARS_MAX));
    }
    Ok(asked.unwrap_or(SECTION_CHARS_DEFAULT))
}

/// A parameter this server will not take, named so the caller can see which.
///
/// `invalid_params` and not `resource_not_found`, because the two say
/// different things and §11.2 is about keeping them apart: the path named a
/// resource that exists, and the argument carried with it is the part that
/// is wrong. A not-found here would invite a caller to go looking for the
/// page instead of fixing the query.
fn bad_query(uri: &str, offender: &str) -> ErrorData {
    ErrorData::invalid_params(
        format!("{uri}: unknown or malformed parameter `{offender}`; only `max_chars=N` is taken"),
        None,
    )
}

fn budget_meta(
    page: &SectionResponse,
    max_chars: usize,
    omitted_lists: crate::tools::ListsOmitted,
) -> MetaObject {
    let omitted: usize = page
        .sections
        .iter()
        .map(|section| section.omitted_chars)
        .sum();
    let bodies_cut = page.sections.iter().any(|section| section.truncated);
    let mut meta = MetaObject::new();
    meta.0
        .insert(META_MAX_CHARS.to_string(), (max_chars as u64).into());
    // Body or list, the same meaning `SectionOut::truncated` carries.
    meta.0.insert(
        META_TRUNCATED.to_string(),
        (bodies_cut || omitted_lists.any()).into(),
    );
    meta.0
        .insert(META_OMITTED.to_string(), (omitted as u64).into());
    meta.0.insert(
        META_OMITTED_HEADINGS.to_string(),
        (omitted_lists.available_headings as u64).into(),
    );
    meta.0.insert(
        META_OMITTED_OTHER_SECTIONS.to_string(),
        (omitted_lists.other_sections as u64).into(),
    );
    meta.0.insert(
        META_OMITTED_SEE_ALSO.to_string(),
        (omitted_lists.see_also as u64).into(),
    );
    meta
}

async fn read_stats(index: &Index, uri: &str) -> Result<ReadResourceResponse, ErrorData> {
    let (stats, semantic_ready) = index
        .with(move |index| Ok((index.stats()?, index.semantic_ready())))
        .await?;
    // The same derivation the search response uses, from the same three
    // facts, so the two resources §38.6 found contradicting each other now
    // cannot. This door is the one that answers on a cold index, so it is
    // the only one that ever reports `retrieval: "none"` (§41.4).
    let retrieval = crate::index::derive_retrieval(
        index.has_semantic(),
        semantic_ready,
        Some(stats.pages as u64),
    );
    // The build goes beside the index's own counts rather than inside
    // `IndexStats`, because it is a fact about the process and not about
    // what is stored. A caller freezing a baseline reads this resource for
    // the corpus size anyway (§18), so it is the one place where naming the
    // build costs nothing and gets recorded by habit.
    let json = serde_json::to_value(&stats)
        .and_then(|mut value| {
            if let Some(object) = value.as_object_mut() {
                object.insert(
                    "server_build".to_string(),
                    serde_json::Value::String(crate::BUILD.to_string()),
                );
                // Beside `server_build` for the same reason it is here: both
                // are facts about the process rather than about what is
                // stored, and `embedding_model` and `semantic_recall` above
                // them are facts about the index as it was last built. §38.6
                // row one is a process that reported 93.9% recall and could
                // not perform a single semantic retrieval; these two fields
                // are what now says so in the same response.
                if let Ok(value) = serde_json::to_value(retrieval)
                    && let Some(fields) = value.as_object()
                {
                    for (key, value) in fields {
                        object.insert(key.clone(), value.clone());
                    }
                }
            }
            serde_json::to_string_pretty(&value)
        })
        .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
    let contents = ResourceContents::text(json, uri).with_mime_type(STATS_MIME);
    Ok(ReadResourceResult::new(vec![contents]).into())
}

/// A URI this server's grammar does not describe at all.
fn not_found(uri: &str) -> ErrorData {
    ErrorData::resource_not_found(format!("no such manual resource: {uri}"), None)
}

/// A read against an index with nothing in it.
///
/// `resource_not_found` rather than §38.2's `-32602`, because the URI is
/// well formed and the page's absence is total: nothing is indexed. The text
/// is the tools' own (`crate::tools::COLD_INDEX`), so a model that meets
/// this through either door is told the same thing and told to make the same
/// call. DESIGN.md §42.3.
fn cold_index(uri: &str) -> ErrorData {
    ErrorData::resource_not_found(format!("{uri}: {}", crate::tools::COLD_INDEX), None)
}

/// A well-formed URI naming a page this host does not carry.
fn no_such_page(uri: &str, name: &str) -> ErrorData {
    ErrorData::resource_not_found(
        format!("{uri}: this host's manual has no page named `{name}`"),
        None,
    )
}

/// A well-formed URI naming a page that exists and a section of it that does
/// not, with the sections it does have, spelled as URI segments.
///
/// Still `resource_not_found`, after considering a separate code for it.
/// §26.9's complaint about this error was that the server answered it for a
/// URI the server itself had emitted, which invited the caller to go looking
/// for a page that was not the problem — and the answer to that is to stop
/// emitting the URI, which is what the codec does. The code is then simply
/// correct: the named resource does not exist. What was missing is the only
/// part §11.2 ever asked for, which is that an error say which half is
/// wrong and what would be right instead.
///
/// The headings are listed in their encoded form because the caller is
/// holding a URI, not a tool argument, and the encoded form is the thing it
/// can paste. This is also the whole migration path for a URI written down
/// under the old scheme: `.../EXPORT_OK` now fails, and the failure names
/// `EXPORT%5FOK`.
///
/// Bounded, because a page can have a hundred headings and this is an error
/// message. A caller that wants all of them reads the page resource, which
/// the message names.
fn no_such_section(uri: &str, page: &SectionResponse) -> ErrorData {
    const LISTED: usize = 16;
    let total = page.available_headings.len();
    let listed: Vec<String> = page
        .available_headings
        .iter()
        .take(LISTED)
        .map(|heading| manpage_parser::uri::encode_heading(heading))
        .collect();
    let more = if total > listed.len() {
        format!(
            ", and {} more — read `man://{}/{}` for all of them",
            total - listed.len(),
            page.section,
            manpage_parser::uri::encode_name(&page.page_name)
        )
    } else {
        String::new()
    };
    ErrorData::resource_not_found(
        format!(
            "{uri}: {}({}) has no such section; it has {}{more}",
            page.page_name,
            page.section,
            listed.join(", "),
        ),
        None,
    )
}

/// A page without a heading: what it is, and what you could ask for next.
///
/// Each list says when the budget cut it, in the place the reader finds out
/// — which is §18.5's argument for the prose note, kept beside §38.3's
/// machine-readable `_meta` keys rather than replaced by them.
fn render_page(page: &SectionResponse, omitted: crate::tools::ListsOmitted) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "# {}({})", page.page_name, page.section);
    if let Some(summary) = &page.summary {
        let _ = writeln!(out, "\n{summary}");
    }
    if !page.sections.is_empty() {
        out.push('\n');
        out.push_str(&render_sections(page));
    }
    if !page.available_headings.is_empty() {
        let _ = writeln!(out, "\n## Headings\n");
        for heading in &page.available_headings {
            let _ = writeln!(
                out,
                "- `man://{}/{}/{}`",
                page.section,
                manpage_parser::uri::encode_name(&page.page_name),
                manpage_parser::uri::encode_heading(heading)
            );
        }
        if omitted.available_headings > 0 {
            let _ = writeln!(
                out,
                "\n*({} more headings omitted: ask again with a larger \
                 ?max_chars=N)*",
                omitted.available_headings
            );
        }
    }
    if !page.other_sections.is_empty() {
        let _ = writeln!(out, "\n## Also in\n");
        for section in &page.other_sections {
            let _ = writeln!(
                out,
                "- `man://{}/{}`",
                section,
                manpage_parser::uri::encode_name(&page.page_name)
            );
        }
        if omitted.other_sections > 0 {
            let _ = writeln!(out, "\n*({} more omitted)*", omitted.other_sections);
        }
    }
    if !page.see_also.is_empty() {
        let _ = writeln!(out, "\n## See also\n");
        for reference in &page.see_also {
            let here = if reference.exists_locally {
                format!(
                    " — `man://{}/{}`",
                    reference.target_section,
                    manpage_parser::uri::encode_name(&reference.target_name)
                )
            } else {
                " — not installed here".to_string()
            };
            let summary = reference
                .one_line_summary
                .as_deref()
                .map(|line| format!(": {line}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "- {}({}){summary}{here}",
                reference.target_name, reference.target_section
            );
        }
        if omitted.see_also > 0 {
            let _ = writeln!(
                out,
                "\n*({} more omitted: `get_see_also` returns them all)*",
                omitted.see_also
            );
        }
    }
    // A list the budget emptied entirely prints no heading at all, so say so
    // once rather than leaving a caller to infer absence from silence —
    // which is the mistake §26.4 and §38.3 are both about.
    if page.see_also.is_empty() && omitted.see_also > 0 {
        let _ = writeln!(
            out,
            "\n*({} cross references omitted: `get_see_also` returns them \
             all)*",
            omitted.see_also
        );
    }
    if page.available_headings.is_empty() && omitted.available_headings > 0 {
        let _ = writeln!(
            out,
            "\n*({} headings omitted: ask again with a larger ?max_chars=N)*",
            omitted.available_headings
        );
    }
    out
}

fn render_sections(page: &SectionResponse) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for section in &page.sections {
        let _ = writeln!(out, "## {}\n", section.heading);
        out.push_str(&section.body);
        if !section.body.ends_with('\n') {
            out.push('\n');
        }
        if section.truncated {
            let _ = writeln!(
                out,
                "\n*(truncated: {} more characters)*",
                section.omitted_chars
            );
        }
        out.push('\n');
    }
    out
}
