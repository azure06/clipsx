//! Rust-owned clipboard output policies, reconstruction, and paste simulation.

use crate::{
    clipboard::{contract::ClipboardAdapter, plain_text_representation, SystemClipboardAdapter},
    history::{CapturedPayload, CapturedRepresentation, HistoryRepository},
};
use anyhow::Result;
use serde::Deserialize;

pub mod paste;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardOutputDisposition {
    Copy,
    Paste,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ClipboardOutputSource {
    Original {
        clip_id: String,
    },
    PlainText {
        clip_id: String,
    },
    Derived {
        job_id: String,
    },
    DerivedOutput {
        job_id: String,
        ordinal: u32,
    },
    LiteralText {
        text: String,
        source_clip_id: Option<String>,
        html: Option<String>,
    },
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardOutputRequest {
    pub disposition: ClipboardOutputDisposition,
    pub source: ClipboardOutputSource,
}

async fn resolve_source(
    source: &ClipboardOutputSource,
    history: &HistoryRepository,
) -> Result<(Vec<CapturedRepresentation>, Option<String>)> {
    let (representations, source_clip_id) = match source {
        ClipboardOutputSource::Original { clip_id } => (
            history.reconstruction(clip_id).await?,
            Some(clip_id.clone()),
        ),
        ClipboardOutputSource::PlainText { clip_id } => (
            history.plain_text_reconstruction(clip_id).await?,
            Some(clip_id.clone()),
        ),
        ClipboardOutputSource::Derived { job_id } => (
            crate::extensions::jobs::output(history, job_id).await?,
            sqlx::query_scalar(
                "SELECT source_clip_id FROM extension_jobs WHERE id=? AND status='completed'",
            )
            .bind(job_id)
            .fetch_optional(&history.pool)
            .await?,
        ),
        ClipboardOutputSource::DerivedOutput { job_id, ordinal } => (
            crate::extensions::jobs::output_at(history, job_id, *ordinal).await?,
            sqlx::query_scalar(
                "SELECT source_clip_id FROM extension_jobs WHERE id=? AND status='completed'",
            )
            .bind(job_id)
            .fetch_optional(&history.pool)
            .await?,
        ),
        ClipboardOutputSource::LiteralText {
            text,
            source_clip_id,
            ..
        } => (
            vec![plain_text_representation(text.clone())],
            source_clip_id.clone(),
        ),
    };
    Ok((output_formats(source, representations), source_clip_id))
}

/// Compose transient formats once for both Copy and Paste. Original clips keep
/// their captured representations, regardless of which view is on screen.
fn output_formats(
    source: &ClipboardOutputSource,
    mut representations: Vec<CapturedRepresentation>,
) -> Vec<CapturedRepresentation> {
    use crate::contributions::sanitize_clipboard_html;
    let html = match source {
        ClipboardOutputSource::LiteralText { html, .. } => {
            html.as_deref().map(sanitize_clipboard_html)
        }
        ClipboardOutputSource::Derived { .. } | ClipboardOutputSource::DerivedOutput { .. } => {
            let mut has_html = false;
            let mut markdown = None;
            let mut plain = None;
            let single = representations.len() == 1;
            for rep in &mut representations {
                let CapturedPayload::Text(text) = &mut rep.payload else {
                    continue;
                };
                match rep.canonical_mime_type.as_deref() {
                    Some("text/html") => {
                        *text = sanitize_clipboard_html(text);
                        has_html = true;
                        if single {
                            plain = Some(crate::text::html_visible_text(text));
                        }
                    }
                    Some("text/markdown") if markdown.is_none() => markdown = Some(text.as_str()),
                    _ => {}
                }
            }
            let generated = markdown.filter(|_| !has_html).map(markdown_html);
            if let Some(text) = plain {
                representations.push(plain_text_representation(text));
            }
            generated
        }
        _ => None,
    };
    if let (Some(html), Some(first)) = (
        html.filter(|value| !value.is_empty()),
        representations.first(),
    ) {
        representations.insert(
            0,
            CapturedRepresentation {
                format_key: "mime:text/html".into(),
                canonical_mime_type: Some("text/html".into()),
                native_type: None,
                platform: first.platform.clone(),
                capture_priority: 0,
                payload: CapturedPayload::Text(html),
            },
        );
    }
    with_portable_plain_text_companion(representations)
}

fn markdown_html(markdown: &str) -> String {
    use pulldown_cmark::{html, Event, Options, Parser};
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events = Parser::new_ext(markdown, options).map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        Event::TaskListMarker(checked) => Event::Text(if checked { "[x] " } else { "[ ] " }.into()),
        other => other,
    });
    let mut fragment = String::new();
    html::push_html(&mut fragment, events);
    crate::contributions::sanitize_clipboard_html(&fragment)
}

/// Typed source formats keep the exact source as their plain-text fallback.
fn with_portable_plain_text_companion(
    mut representations: Vec<CapturedRepresentation>,
) -> Vec<CapturedRepresentation> {
    if representations
        .iter()
        .any(|representation| representation.canonical_mime_type.as_deref() == Some("text/plain"))
    {
        return representations;
    }
    let text = representations
        .iter()
        .find_map(|representation| portable_plain_text_source(representation).map(str::to_owned));
    if let Some(text) = text {
        representations.push(plain_text_representation(text));
    }
    representations
}

fn portable_plain_text_source(representation: &CapturedRepresentation) -> Option<&str> {
    let CapturedPayload::Text(text) = &representation.payload else {
        return None;
    };
    let mime = representation.canonical_mime_type.as_deref()?;
    let is_source_text = (mime.starts_with("text/") && !matches!(mime, "text/html" | "text/rtf"))
        || matches!(
            mime,
            "application/json"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/xml"
                | "image/svg+xml"
        );
    is_source_text.then_some(text)
}

/// Resolves and writes every copy/paste source through the platform adapter so
/// self-write suppression and native reconstruction cannot be bypassed.
pub async fn write_source(
    source: &ClipboardOutputSource,
    history: &HistoryRepository,
) -> Result<()> {
    let mut adapter = SystemClipboardAdapter::new();
    write_source_with_adapter(&mut adapter, source, history).await
}

async fn write_source_with_adapter(
    adapter: &mut dyn ClipboardAdapter,
    source: &ClipboardOutputSource,
    history: &HistoryRepository,
) -> Result<()> {
    let (representations, source_clip_id) = resolve_source(source, history).await?;
    adapter.write(&representations)?;
    if let Some(clip_id) = source_clip_id {
        history.touch(&clip_id).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        foundation::{self, AppRoots},
        history::{CaptureSettings, CapturedPayload, CapturedSnapshot},
    };

    #[derive(Default)]
    struct RecordingAdapter {
        writes: Vec<Vec<CapturedRepresentation>>,
    }

    impl ClipboardAdapter for RecordingAdapter {
        fn snapshot_token(&mut self) -> Result<u64> {
            Ok(1)
        }

        fn capture_once(&mut self, _token: u64) -> Result<CapturedSnapshot> {
            anyhow::bail!("capture is not used by output tests")
        }

        fn write(&mut self, representations: &[CapturedRepresentation]) -> Result<u64> {
            self.writes.push(representations.to_vec());
            Ok(self.writes.len() as u64)
        }
    }

    #[test]
    fn request_uses_the_frontend_camel_case_wire_shape() {
        assert_eq!(
            serde_json::from_value::<ClipboardOutputRequest>(serde_json::json!({
                "disposition": "copy",
                "source": {
                    "kind": "literal_text",
                    "text": "#FF0040",
                    "sourceClipId": "clip-1"
                }
            }))
            .unwrap(),
            ClipboardOutputRequest {
                disposition: ClipboardOutputDisposition::Copy,
                source: ClipboardOutputSource::LiteralText {
                    text: "#FF0040".into(),
                    source_clip_id: Some("clip-1".into()),
                    html: None,
                },
            }
        );
    }

    fn typed_text(mime: &str, text: &str) -> CapturedRepresentation {
        CapturedRepresentation {
            format_key: format!("mime:{mime}"),
            canonical_mime_type: Some(mime.into()),
            native_type: None,
            platform: "windows".into(),
            capture_priority: 10,
            payload: CapturedPayload::Text(text.into()),
        }
    }

    #[test]
    fn derived_markdown_offers_safe_html_and_exact_source_once() {
        let source = ClipboardOutputSource::DerivedOutput {
            job_id: "job".into(),
            ordinal: 0,
        };
        let markdown = "| Person | Task |\n| --- | --- |\n| **雪** | A & B |\n\n[Link](https://example.org) [bad](javascript:alert) <b>literal</b>";
        let output = output_formats(&source, vec![typed_text("text/markdown", markdown)]);
        assert_eq!(output.len(), 3);
        assert_eq!(output[0].canonical_mime_type.as_deref(), Some("text/html"));
        let CapturedPayload::Text(html) = &output[0].payload else {
            panic!()
        };
        assert!(html.contains("<table>") && html.contains("<th>Person</th>"));
        assert!(html.contains("<td><strong>雪</strong></td>"));
        assert!(html.contains("A &amp; B") && html.contains("&lt;b&gt;literal&lt;/b&gt;"));
        assert!(html.contains("href=\"https://example.org\""));
        assert!(!html.contains("javascript:"));
        for (rep, mime) in output[1..].iter().zip(["text/markdown", "text/plain"]) {
            assert_eq!(rep.canonical_mime_type.as_deref(), Some(mime));
            assert!(matches!(&rep.payload, CapturedPayload::Text(value) if value == markdown));
        }
    }

    #[test]
    fn derived_html_and_rendered_selections_share_sanitization() {
        let fragment = "<strong onclick='bad()'>Hi &amp; bye</strong><script>bad()</script>";
        let source = ClipboardOutputSource::Derived {
            job_id: "job".into(),
        };
        let output = output_formats(&source, vec![typed_text("text/html", fragment)]);
        assert_eq!(output.len(), 2);
        assert!(matches!(&output[1].payload, CapturedPayload::Text(value) if value == "Hi & bye"));
        let selection = ClipboardOutputSource::LiteralText {
            text: "Hi".into(),
            source_clip_id: None,
            html: Some(fragment.into()),
        };
        let selected = output_formats(&selection, vec![plain_text_representation("Hi".into())]);
        assert_eq!(selected.len(), 2);
        assert!(matches!(&selected[1].payload, CapturedPayload::Text(value) if value == "Hi"));
        for reps in [&output, &selected] {
            assert!(
                matches!(&reps[0].payload, CapturedPayload::Text(value) if value == "<strong>Hi &amp; bye</strong>")
            );
        }
        let bundle = output_formats(
            &source,
            vec![
                typed_text("text/markdown", "**a**"),
                typed_text("text/html", fragment),
                typed_text("text/plain", "given"),
            ],
        );
        assert_eq!(bundle.len(), 3);
        assert!(matches!(&bundle[2].payload, CapturedPayload::Text(value) if value == "given"));
        let plain = output_formats(&source, vec![typed_text("text/plain", "**literal**")]);
        assert_eq!(plain.len(), 1);
    }

    #[test]
    fn typed_text_output_gets_one_transient_plain_text_companion() {
        let output = with_portable_plain_text_companion(vec![typed_text(
            "text/markdown",
            "| name |\n| --- |\n| 雪 |",
        )]);
        assert_eq!(output.len(), 2);
        assert_eq!(
            output[0].canonical_mime_type.as_deref(),
            Some("text/markdown")
        );
        assert!(matches!(
            &output[1].payload,
            CapturedPayload::Text(text) if text == "| name |\n| --- |\n| 雪 |"
        ));
        assert_eq!(output[1].canonical_mime_type.as_deref(), Some("text/plain"));

        assert_eq!(
            with_portable_plain_text_companion(vec![
                typed_text("application/json", "{\"ok\":true}"),
                typed_text("text/plain", "already portable"),
            ])
            .len(),
            2,
            "a native plain-text representation must never be duplicated"
        );
    }

    #[test]
    fn rich_markup_and_binary_output_do_not_get_raw_plain_text_companions() {
        let html = with_portable_plain_text_companion(vec![typed_text("text/html", "<b>Ada</b>")]);
        assert_eq!(html.len(), 1);
        let rtf = with_portable_plain_text_companion(vec![typed_text("text/rtf", "{\\rtf1 Ada}")]);
        assert_eq!(rtf.len(), 1);
        let binary = CapturedRepresentation {
            format_key: "mime:image/png".into(),
            canonical_mime_type: Some("image/png".into()),
            native_type: None,
            platform: "windows".into(),
            capture_priority: 10,
            payload: CapturedPayload::Binary(vec![137, 80, 78, 71]),
        };
        assert_eq!(with_portable_plain_text_companion(vec![binary]).len(), 1);
    }

    #[tokio::test]
    async fn typed_text_copy_has_plain_companion_without_mutating_source() {
        let temp = tempfile::TempDir::new().unwrap();
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        foundation::prepare(&roots).await.unwrap();
        let history = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let markdown = typed_text("text/markdown", "| name |\n| --- |\n| Ada |");
        let (clip_id, _) = history
            .capture(
                CapturedSnapshot {
                    token: 1,
                    source_app_name: Some("Output test".into()),
                    source_app_id: None,
                    format_observations: Vec::new(),
                    representations: vec![markdown.clone()],
                },
                &CaptureSettings::default(),
            )
            .await
            .unwrap();
        let mut adapter = RecordingAdapter::default();
        write_source_with_adapter(
            &mut adapter,
            &ClipboardOutputSource::Original {
                clip_id: clip_id.clone(),
            },
            &history,
        )
        .await
        .unwrap();

        for representations in &adapter.writes {
            assert_eq!(representations.len(), 2);
            assert_eq!(
                representations[0].canonical_mime_type.as_deref(),
                Some("text/markdown")
            );
            assert_eq!(
                representations[1].canonical_mime_type.as_deref(),
                Some("text/plain")
            );
        }
        let saved = history.reconstruction(&clip_id).await.unwrap();
        assert_eq!(saved.len(), 1, "clipboard companions must not be persisted");
        assert_eq!(
            saved[0].canonical_mime_type.as_deref(),
            Some("text/markdown")
        );
    }

    #[tokio::test]
    async fn every_source_uses_one_adapter_and_literal_output_only_touches_its_source() {
        let temp = tempfile::TempDir::new().unwrap();
        let roots = AppRoots {
            data: temp.path().join("data"),
            config: temp.path().join("config"),
        };
        foundation::prepare(&roots).await.unwrap();
        let history = HistoryRepository::connect(&roots.database(), roots.clipboard_data())
            .await
            .unwrap();
        let (clip_id, _) = history
            .capture(
                CapturedSnapshot {
                    token: 1,
                    source_app_name: Some("Output test".into()),
                    source_app_id: None,
                    format_observations: Vec::new(),
                    representations: vec![plain_text_representation("hello".into())],
                },
                &CaptureSettings::default(),
            )
            .await
            .unwrap();
        let sources = [
            ClipboardOutputSource::Original {
                clip_id: clip_id.clone(),
            },
            ClipboardOutputSource::PlainText {
                clip_id: clip_id.clone(),
            },
            ClipboardOutputSource::LiteralText {
                text: "#FF0040".into(),
                source_clip_id: Some(clip_id.clone()),
                html: None,
            },
        ];
        let mut adapter = RecordingAdapter::default();

        for source in &sources {
            write_source_with_adapter(&mut adapter, source, &history)
                .await
                .unwrap();
        }

        assert_eq!(adapter.writes.len(), sources.len());
        assert!(matches!(
            &adapter.writes[2][0].payload,
            CapturedPayload::Text(value) if value == "#FF0040"
        ));
        let clip_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clip_items")
            .fetch_one(&history.pool)
            .await
            .unwrap();
        let access_count: i64 =
            sqlx::query_scalar("SELECT access_count FROM clip_items WHERE id=?")
                .bind(&clip_id)
                .fetch_one(&history.pool)
                .await
                .unwrap();
        assert_eq!(
            clip_count, 1,
            "literal output must not create a history entry"
        );
        assert_eq!(
            access_count, 3,
            "each source-linked output touches the source clip"
        );
    }
}
