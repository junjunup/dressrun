//! `curl … | sh` downloads a script and runs it. We download it once and keep it, so that what runs
//! for real is what was rehearsed.

use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// A script that was downloaded, and the line that runs it from there.
pub struct Script {
    pub file: PathBuf,
    pub line: String,
}

impl Script {
    pub fn new(line: &str, download: Range<usize>, file: PathBuf) -> Script {
        let quoted = file.to_string_lossy().replace('\'', r"'\''");
        let line = format!("{}/bin/cat '{quoted}'{}", &line[..download.start], &line[download.end..]);
        Script { file, line }
    }

    pub fn text(&self) -> io::Result<String> {
        fs::read(&self.file).map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}

impl Drop for Script {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.file);
    }
}

/// Where in a line for the shell the one download is whose output goes to a program, as in
/// `curl URL | sh`, `sh -c "$(curl URL)"` or `sh <(curl URL)`. In doubt there is none.
pub fn download(line: &str) -> Option<Range<usize>> {
    let starts = ["curl ", "wget "].iter().flat_map(|name| line.match_indices(name)).map(|(i, _)| i);
    let mut starts = starts.filter(|i| !line[..*i].ends_with(|c: char| c.is_alphanumeric() || "-_./'\"=$".contains(c)));
    let start = starts.next()?;
    if starts.next().is_some() {
        return None;
    }
    let (mut quote, mut end) = (None, None);
    for (i, c) in line[start..].char_indices() {
        match (quote, c) {
            (_, '\\' | '`' | '$' | '\n') => return None,
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '|' | ')' | ';' | '&' | '<' | '>') => {
                end = Some(start + i);
                break;
            }
            _ => {}
        }
    }
    let end = end?;
    let (before, after) = (line[..start].trim_end(), &line[end..]);
    let inside = before.ends_with("$(") || before.ends_with("<(");
    let piped = after.starts_with('|') && !after.starts_with("||") && !after.starts_with("|&");
    if !(piped || inside && after.starts_with(')')) {
        return None;
    }
    let download = line[start..end].trim_end();
    (download.contains("://") && to_stdout(download)).then(|| start..start + download.len())
}

fn to_stdout(download: &str) -> bool {
    let words: Vec<_> = download.split_whitespace().collect();
    let short = |w: &str, c: char| w.starts_with('-') && !w.starts_with("--") && w.contains(c);
    let to_dash = |w: &str, i: usize| w.ends_with('-') || words.get(i + 1).is_some_and(|next| *next == "-");
    if words[0] == "wget" {
        return words
            .iter()
            .enumerate()
            .any(|(i, w)| (short(w, 'O') || w.starts_with("--output-document")) && to_dash(w, i));
    }
    !words.iter().enumerate().any(|(i, w)| {
        short(w, 'O')
            || w.starts_with("--remote-name")
            || (short(w, 'o') || w.starts_with("--output")) && !to_dash(w, i)
    })
}

/// Where the script goes: next to the stage, where the command cannot write.
pub fn place(stage: &Path) -> PathBuf {
    stage.with_extension("script")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_download() {
        let found = |line: &str| download(line).map(|r| line[r].to_string());
        for (line, expected) in [
            ("curl -fsSL https://a.example/x | sh", "curl -fsSL https://a.example/x"),
            (
                "curl --proto '=https' -sSf https://a.example | sh -s -- -y",
                "curl --proto '=https' -sSf https://a.example",
            ),
            ("X=1 /bin/bash -c \"$(curl -fsSL https://a.example/x)\"", "curl -fsSL https://a.example/x"),
            ("sh <( curl -s 'https://a.example/?a=1&b=2' )", "curl -s 'https://a.example/?a=1&b=2'"),
            ("curl -o- https://a.example | bash", "curl -o- https://a.example"),
            ("cd x && wget -qO- https://a.example | sh", "wget -qO- https://a.example"),
        ] {
            assert_eq!(found(line).as_deref(), Some(expected), "{line}");
        }
        for line in [
            "curl -o x https://a.example | sh",
            "curl -LO https://a.example/x",
            "curl https://a.example/x > y",
            "curl https://a.example/x || sh",
            "curl $URL | sh",
            "wget https://a.example | sh",
            "curl https://a.example | sh; curl https://b.example | sh",
            "sh -c 'curl https://a.example | sh'",
            "my-curl https://a.example | sh",
            "echo curl",
        ] {
            assert_eq!(found(line), None, "{line}");
        }
    }

    #[test]
    fn runs_it_from_the_file() {
        let line = "sh -c \"$(curl https://a.example)\" x";
        let script = Script::new(line, download(line).unwrap(), "/a b/it's".into());
        assert_eq!(script.line, r#"sh -c "$(/bin/cat '/a b/it'\''s')" x"#);
    }
}
