//! Reference examples for small local models: tldr pages plus request/command
//! pairs from the log. Small models know what they want but invent flags; a few
//! real examples of the right tools fix most of that. See docs/DESIGN.md §13.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::proto::Shell;
use crate::validate::binaries::{Resolver, command_words};

const STOP: &[&str] = &[
    "a", "an", "and", "all", "are", "as", "at", "by", "each", "every", "for", "from", "here", "i",
    "in", "into", "is", "it", "its", "me", "my", "of", "on", "or", "that", "the", "their", "them",
    "this", "to", "which", "with", "using", "use", "show", "print", "display", "specific", "given",
    "please", "how", "do", "what",
];

/// Lowercase alphanumeric words, stop words dropped, plural/verb endings trimmed.
pub fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && !STOP.contains(w))
        .map(|w| {
            for end in ["ing", "ed", "es", "s", "e"] {
                if let Some(stem) = w.strip_suffix(end)
                    && stem.chars().count() >= 3
                {
                    return stem.to_string();
                }
            }
            w.to_string()
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Example {
    pub request: String,
    pub command: String,
}

struct Doc {
    ex: Example,
    tf: HashMap<String, f32>,
    len: f32,
}

/// BM25 index over tldr examples.
#[derive(Default)]
pub struct Tldr {
    docs: Vec<Doc>,
    postings: HashMap<String, Vec<usize>>,
    avg_len: f32,
    /// Page title (`git commit`) -> what the command is for, and its examples.
    pages: HashMap<String, (String, Vec<Example>)>,
}

/// `{{[-l|--long]}}` -> `--long`, `{{path/to/file}}` -> `path/to/file`.
fn unplaceholder(cmd: &str) -> String {
    let mut out = String::new();
    let mut rest = cmd;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find("}}") else {
            return out + &rest[i..];
        };
        let inner = &rest[i + 2..i + j];
        let options = inner.strip_prefix('[').and_then(|s| s.strip_suffix(']'));
        out.push_str(match options.and_then(|s| s.split_once('|')) {
            Some((_, long)) => long,
            None => inner,
        });
        rest = &rest[i + j + 2..];
    }
    out + rest
}

/// (page description, examples) of one tldr markdown page.
fn parse_page(text: &str) -> (String, Vec<Example>) {
    let mut about = String::new();
    let mut examples = Vec::new();
    let mut request: Option<String> = None;
    for line in text.lines().map(str::trim) {
        if let Some(d) = line.strip_prefix("> ") {
            if about.is_empty() {
                about = d.to_string();
            }
        } else if let Some(r) = line.strip_prefix("- ") {
            request = Some(r.trim_end_matches(':').replace(['[', ']', '`'], ""));
        } else if let Some(c) = line.strip_prefix('`').and_then(|c| c.strip_suffix('`'))
            && let Some(request) = request.take()
        {
            examples.push(Example {
                request,
                command: unplaceholder(c),
            });
        }
    }
    (about, examples)
}

impl Tldr {
    /// Loads `<dir>/common` and the current platform's pages. A missing
    /// directory is an empty index.
    pub fn load(dir: &Path) -> Self {
        let os = match std::env::consts::OS {
            "macos" => "osx",
            os => os,
        };
        let mut t = Tldr::default();
        for sub in ["common", os] {
            let Ok(entries) = std::fs::read_dir(dir.join(sub)) else {
                continue;
            };
            for path in entries.flatten().map(|e| e.path()) {
                if path.extension().is_some_and(|e| e == "md")
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    t.add_page(&text);
                }
            }
        }
        t.finish();
        t
    }

    fn add_page(&mut self, text: &str) {
        let (about, examples) = parse_page(text);
        if let Some(title) = text.lines().find_map(|l| l.strip_prefix("# ")) {
            self.pages
                .insert(title.trim().to_string(), (about.clone(), examples.clone()));
        }
        for ex in examples {
            let mut tf: HashMap<String, f32> = HashMap::new();
            // What the example does counts most, then the command, then the page.
            for (s, w) in [(&ex.request, 2.0), (&ex.command, 1.0), (&about, 0.5)] {
                for t in tokens(s) {
                    *tf.entry(t).or_default() += w;
                }
            }
            let len = tf.values().sum();
            self.docs.push(Doc { ex, tf, len });
        }
    }

    fn finish(&mut self) {
        for (i, d) in self.docs.iter().enumerate() {
            for t in d.tf.keys() {
                self.postings.entry(t.clone()).or_default().push(i);
            }
        }
        self.avg_len = self.docs.iter().map(|d| d.len).sum::<f32>() / self.docs.len().max(1) as f32;
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// The page for a command line, the most specific one: (title, about, examples).
    pub fn page(&self, words: &[String]) -> Option<(String, &str, &[Example])> {
        (1..=words.len().min(3)).rev().find_map(|n| {
            let title = words[..n].join(" ");
            let (about, ex) = self.pages.get(&title)?;
            Some((title, about.as_str(), ex.as_slice()))
        })
    }

    /// Best `n` examples whose commands are all installed, at most two per tool.
    pub fn search(&self, query: &str, n: usize, resolver: &Resolver) -> Vec<Example> {
        let mut scores: HashMap<usize, f32> = HashMap::new();
        for t in tokens(query).into_iter().collect::<HashSet<_>>() {
            let Some(post) = self.postings.get(&t) else {
                continue;
            };
            let (total, df) = (self.docs.len() as f32, post.len() as f32);
            let idf = (1.0 + (total - df + 0.5) / (df + 0.5)).ln();
            for &i in post {
                let d = &self.docs[i];
                let tf = d.tf[&t];
                *scores.entry(i).or_default() +=
                    idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * d.len / self.avg_len));
            }
        }
        let mut ranked: Vec<(usize, f32)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut per_tool: HashMap<String, usize> = HashMap::new();
        let mut out = Vec::new();
        for (i, _) in ranked.into_iter().take(200) {
            let ex = &self.docs[i].ex;
            let words = command_words(&ex.command, Shell::Bash);
            let Some(tool) = words.first() else { continue };
            if !words.iter().all(|w| resolver.exists(w)) {
                continue;
            }
            let used = per_tool.entry(tool.clone()).or_default();
            if *used < 2 {
                *used += 1;
                out.push(ex.clone());
                if out.len() == n {
                    break;
                }
            }
        }
        out
    }
}

/// Word overlap in [0, 1] between two requests (Jaccard over tokens).
pub fn overlap(a: &str, b: &str) -> f32 {
    let a: HashSet<String> = tokens(a).into_iter().collect();
    let b: HashSet<String> = tokens(b).into_iter().collect();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(&b).count() as f32 / a.union(&b).count() as f32
}

/// Past pairs most similar to `query`, best first; `pairs` is newest first.
pub fn similar(pairs: &[Example], query: &str, n: usize, min: f32) -> Vec<Example> {
    let mut ranked: Vec<(f32, &Example)> = pairs
        .iter()
        .map(|p| (overlap(query, &p.request), p))
        .filter(|(s, _)| *s >= min)
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut seen = HashSet::new();
    ranked
        .into_iter()
        .filter(|(_, p)| seen.insert(p.command.clone()))
        .take(n)
        .map(|(_, p)| p.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = "# tar\n\n> Archiving utility.\n> More information: <x>.\n\n\
        - [c]reate a g[z]ipped archive and write it to a [f]ile:\n\n\
        `tar czf {{path/to/target.tar.gz}} {{path/to/file1 path/to/file2 ...}}`\n\n\
        - List the contents of a tar file:\n\n`tar {{[-t|--list]}} --file {{a.tar}}`\n";

    fn index() -> Tldr {
        let mut t = Tldr::default();
        t.add_page(PAGE);
        t.add_page("# nope\n\n> Archives.\n\n- Create a gzipped archive:\n\n`nope-tool x`\n");
        t.finish();
        t
    }

    fn resolver() -> Resolver {
        Resolver::new("", ["tar".to_string()], [], Path::new("/"))
    }

    #[test]
    fn parses_pages() {
        let (about, ex) = parse_page(PAGE);
        assert_eq!(about, "Archiving utility.");
        assert_eq!(
            ex[0].request,
            "create a gzipped archive and write it to a file"
        );
        assert_eq!(ex[1].command, "tar --list --file a.tar");
    }

    #[test]
    fn the_most_specific_page_wins() {
        let mut t = index();
        t.add_page("# tar create\n\n> Make one.\n");
        let w = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(t.page(&w("tar create x")).unwrap().1, "Make one.");
        assert_eq!(t.page(&w("tar -tf x")).unwrap().1, "Archiving utility.");
        assert!(t.page(&w("other x")).is_none());
    }

    #[test]
    fn search_ranks_and_skips_tools_that_are_not_installed() {
        let hits = index().search("create gzipped archives", 5, &resolver());
        assert!(hits[0].command.starts_with("tar czf"), "{hits:?}");
        assert!(hits.iter().all(|h| !h.command.contains("nope-tool")));
        assert!(index().search("weather", 5, &resolver()).is_empty());
    }

    #[test]
    fn similar_requests() {
        let p = |r: &str, c: &str| Example {
            request: r.into(),
            command: c.into(),
        };
        let pairs = [
            p("restart bluetooth", "systemctl restart bluetooth"),
            p("list big files", "fd -S +100m"),
        ];
        let got = similar(&pairs, "restart the bluetooth", 3, 0.5);
        assert_eq!(got, [pairs[0].clone()]);
        assert!(similar(&pairs, "weather", 3, 0.1).is_empty());
    }
}
