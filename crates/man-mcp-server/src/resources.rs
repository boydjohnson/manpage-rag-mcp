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
//! The variable segments are encoded and decoded by [`man_parser::uri`] and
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

use man_index::query::{SectionFilter, SectionRequest, SectionResponse};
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
const META_MAX_CHARS: &str = "man-rag/max_chars";
const META_TRUNCATED: &str = "man-rag/truncated";
const META_OMITTED: &str = "man-rag/omitted_chars";

/// The resources that exist without a page being named.
pub fn fixed_list() -> ListResourcesResult {
    let stats = Resource::new(STATS_URI, "index stats")
        .with_description(
            "Index health: pages, chunks, flag entries, environments, the \
             embedding model, measured semantic recall, and when it was last \
             updated.",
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
    let page = ResourceTemplate::new("man://{section}/{name}", "manual page")
        .with_description(
            "A page's summary and the headings it has, e.g. man://1/tar. \
             Takes ?max_chars=N for the body budget.",
        )
        .with_mime_type(PAGE_MIME);
    let heading = ResourceTemplate::new("man://{section}/{name}/{heading}", "page section")
        .with_description(
            "One section of one page, e.g. man://8/mount/EXIT_STATUS. A space \
             in a heading becomes an underscore; a literal underscore, \
             percent or question mark is percent-escaped, so `EXPORT_OK` is \
             man://3pm/NetAddr::IP::Lite/EXPORT%5FOK. Takes ?max_chars=N for \
             the body budget.",
        )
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
    let name = man_parser::uri::decode_name(name);
    let heading = parts.next().map(man_parser::uri::decode_heading);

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
    let found = index.with(move |index| index.get_section(&request)).await?;
    let Some(page) = found else {
        return Err(no_such_page(uri, &name));
    };
    // A heading that was asked for and came back empty is a URI that does
    // not name anything, not a page with nothing to say.
    if heading.is_some() && page.sections.is_empty() {
        return Err(no_such_section(uri, &page));
    }

    let text = match &heading {
        Some(_) => render_sections(&page),
        None => render_page(&page),
    };
    let contents = ResourceContents::text(text, uri)
        .with_mime_type(PAGE_MIME)
        .with_meta(budget_meta(&page, max_chars));
    Ok(ReadResourceResult::new(vec![contents]).into())
}

/// `?max_chars=N`, clamped to the bounds `get_man_section` publishes.
///
/// The same two numbers as the tool, taken from the same constants, because
/// the two doors reach the same text: a resource read that stopped at 20,000
/// where the tool stops at 8,000 was the loosest bound in the server and
/// §18.5 counted that against it. The default is now the tool's default and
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

fn budget_meta(page: &SectionResponse, max_chars: usize) -> MetaObject {
    let omitted: usize = page
        .sections
        .iter()
        .map(|section| section.omitted_chars)
        .sum();
    // Per section and not page-wide: `SectionResponse` carries no
    // truncation flag of its own, because the budget is spent on bodies
    // and a body is what gets cut.
    let truncated = page.sections.iter().any(|section| section.truncated);
    let mut meta = MetaObject::new();
    meta.0
        .insert(META_MAX_CHARS.to_string(), (max_chars as u64).into());
    meta.0.insert(META_TRUNCATED.to_string(), truncated.into());
    meta.0
        .insert(META_OMITTED.to_string(), (omitted as u64).into());
    meta
}

async fn read_stats(index: &Index, uri: &str) -> Result<ReadResourceResponse, ErrorData> {
    let stats = index.with(move |index| index.stats()).await?;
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
        .map(|heading| man_parser::uri::encode_heading(heading))
        .collect();
    let more = if total > listed.len() {
        format!(
            ", and {} more — read `man://{}/{}` for all of them",
            total - listed.len(),
            page.section,
            man_parser::uri::encode_name(&page.page_name)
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
fn render_page(page: &SectionResponse) -> String {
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
                man_parser::uri::encode_name(&page.page_name),
                man_parser::uri::encode_heading(heading)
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
                man_parser::uri::encode_name(&page.page_name)
            );
        }
    }
    if !page.see_also.is_empty() {
        let _ = writeln!(out, "\n## See also\n");
        for reference in &page.see_also {
            let here = if reference.exists_locally {
                format!(
                    " — `man://{}/{}`",
                    reference.target_section,
                    man_parser::uri::encode_name(&reference.target_name)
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
