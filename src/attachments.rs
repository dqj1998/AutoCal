use crate::calendar::Attachment;
use std::path::PathBuf;

pub(crate) const MAX_ATTACHMENTS: usize = 20;
pub(crate) const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;
pub(crate) const MAX_TOTAL_BYTES: u64 = 100 * 1024 * 1024;

pub(crate) struct Delivered {
    pub title: String,
    pub mime_type: String,
    pub file_url: String,
    pub file_id: String,
    pub local: PathBuf,
}

fn clip(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

pub(crate) fn normalize(values: &[Attachment]) -> Vec<Attachment> {
    values
        .iter()
        .filter_map(|attachment| {
            let file_url = clip(attachment.file_url.trim(), 2048);
            let file_id = clip(attachment.file_id.trim(), 256);
            if file_url.is_empty() && file_id.is_empty() {
                return None;
            }
            Some(Attachment {
                file_url,
                title: clip(attachment.title.trim(), 512),
                mime_type: clip(attachment.mime_type.trim(), 256),
                file_id,
            })
        })
        .take(MAX_ATTACHMENTS)
        .collect()
}

pub(crate) fn safe_filename(index: usize, attachment: &Attachment) -> String {
    let title = attachment.title.trim();
    let raw = if title.is_empty() {
        "attachment"
    } else {
        title
    };
    let mapped: String = raw
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '.' | '-' | '_' | ' ') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let mut name = mapped
        .replace("..", "_")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .trim_matches(|character: char| matches!(character, '.' | '-' | ' ' | '_'))
        .to_owned();
    if name.is_empty() || name == "." || name == ".." {
        name = "attachment".into();
    }
    if std::path::Path::new(&name).extension().is_none() {
        name.push_str(match attachment.mime_type.as_str() {
            "application/pdf" => ".pdf",
            "text/plain" => ".txt",
            "text/markdown" => ".md",
            "image/png" => ".png",
            "image/jpeg" => ".jpg",
            _ => ".bin",
        });
    }
    if name.chars().count() > 60 {
        let extension = std::path::Path::new(&name)
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| format!(".{value}"))
            .unwrap_or_default();
        let keep = 60_usize.saturating_sub(extension.chars().count());
        let stem: String = name.chars().take(keep).collect();
        name = format!("{stem}{extension}");
    }
    format!("{:02}-{name}", index + 1)
}

pub(crate) fn prompt_fragment(delivered: &[Delivered]) -> String {
    if delivered.is_empty() {
        return String::new();
    }
    let mut text = String::from(
        "\n\nAttachments downloaded from the Calendar event (read each local file before acting):\n",
    );
    for (index, item) in delivered.iter().enumerate() {
        let title = if item.title.is_empty() {
            "untitled"
        } else {
            item.title.as_str()
        };
        let mime = if item.mime_type.is_empty() {
            "unknown type"
        } else {
            item.mime_type.as_str()
        };
        text.push_str(&format!(
            "{}. {} ({})\n   remote: {}\n   fileId: {}\n   local: {}\n",
            index + 1,
            title,
            mime,
            item.file_url,
            item.file_id,
            item.local.display()
        ));
    }
    text.push_str(
        "If a local attachment is missing or unreadable, stop and report it; do not invent its contents.",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(title: &str, file_id: &str, mime: &str) -> Attachment {
        Attachment {
            file_url: format!("https://drive.example/{file_id}"),
            title: title.into(),
            mime_type: mime.into(),
            file_id: file_id.into(),
        }
    }

    #[test]
    fn normalization_filters_empty_and_bounds_count_and_length() {
        let mut values = vec![Attachment::default()];
        for index in 0..(MAX_ATTACHMENTS + 5) {
            values.push(attachment(
                &format!("file-{index}-{}", "x".repeat(600)),
                &format!("id-{index}"),
                "application/pdf",
            ));
        }
        let normalized = normalize(&values);
        assert_eq!(normalized.len(), MAX_ATTACHMENTS);
        assert_eq!(normalized[0].title.chars().count(), 512);
        assert_eq!(normalized[0].file_id, "id-0");
        assert!(normalized.iter().all(|item| !item.file_id.is_empty()));
    }

    #[test]
    fn filenames_cannot_escape_the_run_directory() {
        let value = attachment("../../etc/passwd", "id", "text/plain");
        let name = safe_filename(0, &value);
        assert!(!name.contains('/'));
        assert!(!name.contains(".."));
        assert!(name.starts_with("01-"));
        assert!(name.ends_with(".txt"));
        assert_eq!(
            safe_filename(1, &attachment("..", "id", "application/pdf")),
            "02-attachment.pdf"
        );
        let long = attachment(&"文".repeat(200), "id", "application/pdf");
        let long_name = safe_filename(2, &long);
        assert!(long_name.chars().count() <= 63);
        assert!(long_name.len() < 255);
    }

    #[test]
    fn prompt_fragment_lists_local_paths_and_remote_metadata() {
        let delivered = vec![Delivered {
            title: "plan.pdf".into(),
            mime_type: "application/pdf".into(),
            file_url: "https://drive.example/plan".into(),
            file_id: "plan".into(),
            local: PathBuf::from("/private/run/incoming/attachments/01-plan.pdf"),
        }];
        let text = prompt_fragment(&delivered);
        assert!(text.contains("plan.pdf"));
        assert!(text.contains("https://drive.example/plan"));
        assert!(text.contains("/private/run/incoming/attachments/01-plan.pdf"));
        assert!(text.contains("do not invent"));
        assert!(prompt_fragment(&[]).is_empty());
    }
}
