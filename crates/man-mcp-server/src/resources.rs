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

use man_index::query::{SectionFilter, SectionRequest};
use rmcp::ErrorData;
use rmcp::model::{
    ListResourceTemplatesResult, ListResourcesResult, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents, ResourceTemplate,
};

use crate::Index;

/// Characters of a section's body a resource read returns.
///
/// Larger than the tool's default, because a caller that asked for one
/// heading by URI has already narrowed to the thing it wants and has no
/// second call available to ask for more of it.
const RESOURCE_CHARS: usize = 20_000;

const STATS_URI: &str = "man://index/stats";

/// The resources that exist without a page being named.
pub fn fixed_list() -> ListResourcesResult {
    let stats = Resource::new(STATS_URI, "index stats")
        .with_description(
            "Index health: pages, chunks, flag entries, environments, the \
             embedding model, measured semantic recall, and when it was last \
             updated.",
        )
        .with_mime_type("application/json");
    ListResourcesResult::with_all_items(vec![stats])
}

/// The page and section templates.
///
/// Not a list of every page: sixteen thousand of them, times the sections
/// each one has, is not a list anybody wants delivered. The templates say
/// how to build the URI, and `search_man` hands back the ones worth reading.
pub fn templates() -> ListResourceTemplatesResult {
    let page = ResourceTemplate::new("man://{section}/{name}", "manual page")
        .with_description("A page's summary and the headings it has, e.g. man://1/tar.")
        .with_mime_type("text/markdown");
    let heading = ResourceTemplate::new("man://{section}/{name}/{heading}", "page section")
        .with_description(
            "One section of one page, e.g. man://8/mount/EXIT_STATUS. Spaces in \
             a heading become underscores.",
        )
        .with_mime_type("text/markdown");
    ListResourceTemplatesResult::with_all_items(vec![page, heading])
}

/// Read one resource.
pub async fn read(index: &Index, uri: &str) -> Result<ReadResourceResponse, ErrorData> {
    if uri == STATS_URI {
        return read_stats(index, uri).await;
    }
    let Some(rest) = uri.strip_prefix("man://") else {
        return Err(not_found(uri));
    };
    let mut parts = rest.splitn(3, '/');
    let (Some(section), Some(name)) = (parts.next(), parts.next()) else {
        return Err(not_found(uri));
    };
    if section.is_empty() || name.is_empty() {
        return Err(not_found(uri));
    }
    // A heading arrives with its spaces as underscores, because a URI path
    // segment cannot hold a space and percent-encoding it would make the
    // URIs unreadable in exactly the place they are most often read: a
    // search hit an agent is about to quote back.
    let heading = parts.next().map(|raw| raw.replace('_', " "));

    let filter: SectionFilter = section.parse().map_err(|_| not_found(uri))?;
    let request = SectionRequest {
        name: name.to_string(),
        section: Some(filter),
        headings: heading.clone().into_iter().collect(),
        max_chars: Some(RESOURCE_CHARS),
        environment: None,
    };
    let found = index.with(move |index| index.get_section(&request)).await?;
    let Some(page) = found else {
        return Err(not_found(uri));
    };
    // A heading that was asked for and came back empty is a URI that does
    // not name anything, not a page with nothing to say.
    if heading.is_some() && page.sections.is_empty() {
        return Err(not_found(uri));
    }

    let text = match &heading {
        Some(_) => render_sections(&page),
        None => render_page(&page),
    };
    Ok(ReadResourceResult::new(vec![ResourceContents::text(text, uri)]).into())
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
    Ok(ReadResourceResult::new(vec![ResourceContents::text(json, uri)]).into())
}

fn not_found(uri: &str) -> ErrorData {
    ErrorData::resource_not_found(format!("no such manual resource: {uri}"), None)
}

/// A page without a heading: what it is, and what you could ask for next.
fn render_page(page: &man_index::query::SectionResponse) -> String {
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
                page.page_name,
                heading.replace(' ', "_")
            );
        }
    }
    if !page.other_sections.is_empty() {
        let _ = writeln!(out, "\n## Also in\n");
        for section in &page.other_sections {
            let _ = writeln!(out, "- `man://{}/{}`", section, page.page_name);
        }
    }
    if !page.see_also.is_empty() {
        let _ = writeln!(out, "\n## See also\n");
        for reference in &page.see_also {
            let here = if reference.exists_locally {
                format!(
                    " — `man://{}/{}`",
                    reference.target_section, reference.target_name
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

fn render_sections(page: &man_index::query::SectionResponse) -> String {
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
