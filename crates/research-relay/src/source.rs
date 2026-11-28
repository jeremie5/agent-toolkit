use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path};

const LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Pin {
    #[serde(rename = "ref")]
    pub locator: String,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

pub(crate) struct Excerpt {
    pub bytes: Vec<u8>,
    pub first: usize,
    pub last: usize,
}

pub(crate) fn citation_link(root: &Path, path: &str, label: &str, line: usize) -> String {
    if path.contains('!') || path.ends_with(".gz") {
        return format!("[{label}]");
    }
    let absolute = root.join(path);
    let target = absolute.to_string_lossy();
    #[cfg(windows)]
    let target = target
        .strip_prefix(r"\\?\UNC\")
        .map(|unc| format!("//{}", unc.replace('\\', "/")))
        .unwrap_or_else(|| {
            target
                .strip_prefix(r"\\?\")
                .unwrap_or(&target)
                .replace('\\', "/")
        });
    format!("[{label}](<{target}:{line}>)")
}

pub(crate) type LineRanges = BTreeMap<String, Vec<(usize, usize)>>;

pub(crate) struct ProofLinks {
    compact: bool,
    aliases: BTreeMap<String, String>,
    literal_spans: BTreeMap<(String, String), BTreeSet<(usize, usize)>>,
    proof_ranges: Option<LineRanges>,
}

impl ProofLinks {
    pub(crate) fn new(compact: bool) -> Self {
        Self {
            compact,
            aliases: BTreeMap::new(),
            literal_spans: BTreeMap::new(),
            proof_ranges: None,
        }
    }

    pub(crate) fn is_compact(&self) -> bool {
        self.compact
    }

    pub(crate) fn track_proof_ranges(&mut self) {
        self.proof_ranges = Some(BTreeMap::new());
    }

    pub(crate) fn record_proof_ranges(&mut self, path: &str, ranges: &[(usize, usize)]) {
        if let Some(proof_ranges) = &mut self.proof_ranges {
            proof_ranges
                .entry(path.to_owned())
                .or_default()
                .extend_from_slice(ranges);
        }
    }

    pub(crate) fn take_proof_ranges(&mut self) -> Option<LineRanges> {
        self.proof_ranges.take()
    }

    pub(crate) fn link(
        &mut self,
        root: &Path,
        alias: &str,
        path: &str,
        label: &str,
        first: usize,
    ) -> String {
        if !self.compact {
            return citation_link(root, path, label, first);
        }
        if alias != path {
            self.aliases.insert(alias.to_owned(), path.to_owned());
        }
        format!("[{label}]")
    }

    pub(crate) fn source_map(&self) -> String {
        if !self.compact || self.aliases.is_empty() {
            return String::new();
        }
        let mut map = String::from("\nSource files\n");
        for (alias, path) in &self.aliases {
            map.push_str(alias);
            map.push(' ');
            map.push_str(path);
            map.push('\n');
        }
        map.pop();
        map
    }

    pub(crate) fn literal_span(
        &mut self,
        root: &Path,
        alias: &str,
        path: &str,
        first: usize,
        last: usize,
    ) -> String {
        self.record_citation_span(alias, path, first, last);
        let label_owner = if self.compact { alias } else { path };
        let label = if first == last {
            format!("{label_owner}:{first}")
        } else {
            format!("{label_owner}:{first}-{last}")
        };
        self.link(root, alias, path, &label, first)
    }

    pub(crate) fn record_citation_span(
        &mut self,
        alias: &str,
        path: &str,
        first: usize,
        last: usize,
    ) {
        if self.compact {
            self.literal_spans
                .entry((alias.to_owned(), path.to_owned()))
                .or_default()
                .insert((first, last));
        }
    }

    pub(crate) fn literal_source_map(&self, root: &Path) -> String {
        if self.literal_spans.is_empty() {
            return String::new();
        }
        format!(
            "\nSource citations\n{}",
            self.literal_links(root).trim_end()
        )
    }

    pub(crate) fn literal_links(&self, root: &Path) -> String {
        use std::fmt::Write;

        let mut map = String::new();
        for ((alias, path), spans) in &self.literal_spans {
            let ranges = spans
                .iter()
                .map(|&(first, last)| {
                    if first == last {
                        first.to_string()
                    } else {
                        format!("{first}-{last}")
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            if alias != path {
                write!(map, "{alias} ").expect("writing to a string");
            }
            let first = spans.first().expect("a recorded source span").0;
            let link = citation_link(root, path, &format!("{path} lines {ranges}"), first);
            writeln!(map, "{link}").expect("writing to a string");
        }
        map
    }
}

fn read_bounded(stream: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "source exceeds 32 MiB");
    Ok(bytes)
}

pub(crate) fn open(root: &Path, locator: &str) -> Result<Vec<u8>> {
    let (name, member) = locator
        .split_once('!')
        .map_or((locator, None), |(name, member)| (name, Some(member)));
    let relative = Path::new(name);
    ensure!(
        !name.is_empty()
            && !relative.is_absolute()
            && relative
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "use a source path relative to --root"
    );
    let path = root
        .join(relative)
        .canonicalize()
        .with_context(|| format!("source unavailable: {name}"))?;
    ensure!(
        path.starts_with(root) && path.is_file(),
        "source escapes --root or is not a file"
    );
    let mut stream = BufReader::new(File::open(path)?);
    let Some(member) = member else {
        return read_bounded(stream);
    };
    let compressed = stream.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if compressed {
        Box::new(GzDecoder::new(stream))
    } else {
        Box::new(stream)
    };
    let mut archive = tar::Archive::new(reader);
    let mut found = None;
    for entry in archive.entries()? {
        let entry = entry?;
        if entry.path()?.as_ref() == Path::new(member) {
            ensure!(
                entry.header().entry_type().is_file(),
                "archive member is not a regular file"
            );
            found = Some(read_bounded(entry)?);
        }
    }
    found.with_context(|| format!("archive member missing: {member}"))
}

pub(crate) fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, value)| format!(
                    "{}:{}",
                    serde_json::to_string(key).expect("serializable key"),
                    canonical(value)
                ))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Number(number) if number.is_f64() => {
            let value = number.as_f64().expect("finite JSON float");
            if value != 0.0 && (value.abs() < 1e-4 || value.abs() >= 1e16) {
                let rendered = format!("{value:e}");
                let (mantissa, exponent) = rendered.split_once('e').expect("scientific format");
                format!(
                    "{mantissa}e{:+03}",
                    exponent.parse::<i32>().expect("scientific exponent")
                )
            } else {
                let mut rendered = value.to_string();
                if !rendered.contains('.') {
                    rendered.push_str(".0");
                }
                rendered
            }
        }
        _ => value.to_string(),
    }
}

fn pointer<'a>(document: &'a str, selector: &str) -> Result<&'a str> {
    let mut raw: &RawValue = serde_json::from_str(document)?;
    for part in selector[1..].split('/') {
        let mut token = String::new();
        let mut characters = part.chars();
        while let Some(character) = characters.next() {
            if character == '~' {
                match characters.next() {
                    Some('0') => token.push('~'),
                    Some('1') => token.push('/'),
                    _ => bail!("invalid JSON pointer escape"),
                }
            } else {
                token.push(character);
            }
        }
        raw = match raw.get().as_bytes().first() {
            Some(b'{') => serde_json::from_str::<BTreeMap<String, &RawValue>>(raw.get())?
                .remove(&token)
                .with_context(|| format!("unknown JSON key: {token}"))?,
            Some(b'[') => {
                ensure!(
                    token == "0"
                        || token
                            .as_bytes()
                            .first()
                            .is_some_and(|b| (b'1'..=b'9').contains(b)),
                    "invalid JSON array index"
                );
                let index: usize = token.parse()?;
                *serde_json::from_str::<Vec<&RawValue>>(raw.get())?
                    .get(index)
                    .context("JSON array index out of range")?
            }
            _ => bail!("JSON pointer traverses a scalar"),
        };
    }
    Ok(raw.get())
}

pub(crate) fn excerpt(root: &Path, locator: &str) -> Result<Excerpt> {
    let (file, selector) = locator
        .rsplit_once('#')
        .context("expected a source #Lstart-Lend, #/pointer, or #file")?;
    let bytes = open(root, file)?;
    excerpt_bytes(&bytes, selector)
}

fn excerpt_bytes(bytes: &[u8], selector: &str) -> Result<Excerpt> {
    if selector == "file" {
        ensure!(
            !bytes.is_empty() && bytes.len() <= 64 * 1024 && std::str::from_utf8(bytes).is_ok(),
            "a whole-file citation requires 1 to 65536 bytes of UTF-8 text"
        );
        return Ok(Excerpt {
            bytes: bytes.to_vec(),
            first: 1,
            last: bytes.split_inclusive(|&byte| byte == b'\n').count(),
        });
    }
    if selector.starts_with('/') {
        let document = std::str::from_utf8(bytes)?;
        let raw = pointer(
            document.strip_prefix('\u{feff}').unwrap_or(document),
            selector,
        )?;
        // RawValue points into the original document, including for nested objects and arrays.
        let offset = raw.as_ptr() as usize - document.as_ptr() as usize;
        let first = document.as_bytes()[..offset]
            .iter()
            .filter(|&&v| v == b'\n')
            .count()
            + 1;
        let last = first + raw.bytes().filter(|&v| v == b'\n').count();
        let value = serde_json::from_str::<Value>(raw)?;
        return Ok(Excerpt {
            bytes: canonical(&value).into_bytes(),
            first,
            last,
        });
    }
    let selector = selector.strip_prefix('L').context("invalid line range")?;
    let (start, end) = selector.split_once('-').unwrap_or((selector, selector));
    let first: usize = start.parse()?;
    let last: usize = end.strip_prefix('L').unwrap_or(end).parse()?;
    ensure!(
        first > 0 && last >= first && last - first < 4096,
        "select 1 to 4096 lines"
    );
    let lines: Vec<_> = bytes
        .split_inclusive(|&byte| byte == b'\n')
        .skip(first - 1)
        .take(last - first + 1)
        .collect();
    ensure!(
        lines.len() == last - first + 1,
        "line selection extends beyond evidence"
    );
    Ok(Excerpt {
        bytes: lines.concat(),
        first,
        last,
    })
}

pub(crate) fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

impl Pin {
    pub fn new(root: &Path, locator: String, role: Option<&str>) -> Result<Self> {
        let sha256 = digest(&excerpt(root, &locator)?.bytes);
        Ok(Self {
            locator,
            sha256,
            role: role.map(str::to_owned),
            focus: None,
        })
    }

    pub fn verify(&self, root: &Path) -> Result<Excerpt> {
        self.verify_excerpt(excerpt(root, &self.locator)?)
    }

    pub(crate) fn verify_snapshot(&self, bytes: &[u8], selector: &str) -> Result<Excerpt> {
        self.verify_excerpt(excerpt_bytes(bytes, selector)?)
    }

    fn verify_excerpt(&self, source: Excerpt) -> Result<Excerpt> {
        ensure!(
            digest(&source.bytes) == self.sha256,
            "evidence changed: {}",
            self.locator
        );
        Ok(source)
    }
}
