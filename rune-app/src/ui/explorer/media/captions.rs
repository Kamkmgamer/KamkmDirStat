use std::{fs::File, io::Read, path::Path};

const MAX_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Captions {
    cues: Vec<Cue>,
}

struct Cue {
    start: f64,
    end: f64,
    prefix_end: f64,
    text: String,
}

pub(super) fn load(path: &Path) -> Result<Captions, String> {
    let file = File::open(path).map_err(|e| format!("Cannot open captions: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read captions: {e}"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("Caption file is too large".into());
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| "Caption file is not UTF-8")?;
    parse(text)
}

impl Captions {
    pub(super) fn at(&self, seconds: f64) -> Option<&str> {
        if !seconds.is_finite() || seconds < 0.0 {
            return None;
        }
        let end = self.cues.partition_point(|cue| cue.start <= seconds);
        for cue in self.cues[..end].iter().rev() {
            if cue.prefix_end <= seconds {
                break;
            }
            if seconds < cue.end {
                return Some(&cue.text);
            }
        }
        None
    }
}

pub(super) fn parse(input: &str) -> Result<Captions, String> {
    let input = input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let input = input
        .lines()
        .map(|line| if line.trim().is_empty() { "" } else { line })
        .collect::<Vec<_>>()
        .join("\n");
    let mut cues = Vec::new();
    for block in input.split("\n\n") {
        let mut lines = block.lines().map(str::trim_end);
        let Some(first) = lines.next() else { continue };
        let first = first.trim();
        if first.starts_with("WEBVTT")
            || first == "STYLE"
            || first == "REGION"
            || first == "NOTE"
            || first.starts_with("NOTE ")
        {
            continue;
        }
        let timing = if first.contains("-->") {
            Some(first)
        } else {
            lines.next()
        };
        let Some((start, rest)) = timing.and_then(|line| line.split_once("-->")) else {
            continue;
        };
        let Some(end) = rest.split_whitespace().next() else {
            continue;
        };
        let (Some(start), Some(end)) = (timestamp(start.trim()), timestamp(end)) else {
            continue;
        };
        if end <= start {
            continue;
        }
        let text = clean_text(&lines.collect::<Vec<_>>().join("\n"));
        if !text.trim().is_empty() {
            cues.push(Cue {
                start,
                end,
                prefix_end: end,
                text,
            });
        }
    }
    if cues.is_empty() {
        return Err("No valid captions found".into());
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    let mut prefix_end = 0.0f64;
    for cue in &mut cues {
        prefix_end = prefix_end.max(cue.end);
        cue.prefix_end = prefix_end;
    }
    Ok(Captions { cues })
}

fn timestamp(value: &str) -> Option<f64> {
    let (whole, millis) = value.rsplit_once(['.', ','])?;
    if millis.len() != 3 || !millis.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parts: Vec<_> = whole.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0u64, *minutes, *seconds),
        [hours, minutes, seconds] => (hours.parse::<u64>().ok()?, *minutes, *seconds),
        _ => return None,
    };
    if minutes.len() != 2
        || seconds.len() != 2
        || !minutes.bytes().all(|b| b.is_ascii_digit())
        || !seconds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<u64>().ok()?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    let whole_seconds = hours
        .checked_mul(3600)?
        .checked_add(minutes * 60 + seconds)?;
    Some(whole_seconds as f64 + millis.parse::<u64>().ok()? as f64 / 1000.0)
}

fn clean_text(input: &str) -> String {
    let mut output = String::new();
    let mut rest = input;
    while !rest.is_empty() {
        if rest.starts_with('<') {
            if let Some(end) = rest.find('>') {
                rest = &rest[end + 1..];
                continue;
            }
        }
        if rest.starts_with('&') {
            if let Some((entity, value)) = [
                ("&amp;", '&'),
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&nbsp;", '\u{a0}'),
                ("&quot;", '"'),
                ("&apos;", '\''),
            ]
            .into_iter()
            .find(|(entity, _)| rest.starts_with(entity))
            {
                output.push(value);
                rest = &rest[entity.len()..];
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        output.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_with_bom_tags_and_crlf() {
        let captions = parse("\u{feff}1\r\n00:00:01,250 --> 00:00:03,000\r\n<i>Hello &amp; welcome</i>\r\nsecond line\r\n\r\n2\r\n01:02:03,000 --> 01:02:04,500\r\nBye").unwrap();
        assert_eq!(captions.at(1.249), None);
        assert_eq!(captions.at(1.25), Some("Hello & welcome\nsecond line"));
        assert_eq!(captions.at(3.0), None);
        assert_eq!(captions.at(3723.0), Some("Bye"));
    }

    #[test]
    fn parses_vtt_settings_notes_and_out_of_order_overlaps() {
        let captions = parse("WEBVTT\n\nNOTE comment\nignored\n\nlate\n00:02.000 --> 00:04.000 align:start\n<v Speaker>Two &lt;three&gt;</v>\n\nearly\n00:01.000 --> 00:05.000\nOne").unwrap();
        assert_eq!(captions.at(1.5), Some("One"));
        assert_eq!(captions.at(2.5), Some("Two <three>"));
        assert_eq!(captions.at(4.0), Some("One"));
        assert_eq!(captions.at(f64::NAN), None);
    }

    #[test]
    fn rejects_invalid_files_and_skips_bad_cues() {
        assert!(parse("1\n00:99:01,000 --> 00:99:02,000\nbad").is_err());
        assert!(parse("WEBVTT\n\n1\n00:02.000 --> 00:01.000\nbackwards").is_err());
        let c = parse("bad\n00:01.000 --> nope\ninvalid\n\ngood\n00:01.000 --> 00:02.000\nvalid")
            .unwrap();
        assert_eq!(c.at(1.5), Some("valid"));
    }

    #[test]
    fn load_enforces_size_and_utf8_limits() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
        assert!(load(file.path()).is_err());
        std::fs::write(file.path(), [0xff]).unwrap();
        assert!(load(file.path()).is_err());
        std::fs::write(file.path(), b"1\n00:00:01,000 --> 00:00:02,000\nhello").unwrap();
        assert_eq!(load(file.path()).unwrap().at(1.5), Some("hello"));
    }
}
