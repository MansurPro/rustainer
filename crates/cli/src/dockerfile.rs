//! Parsing a Dockerfile, and nothing else.
//!
//! Separate from the building so it can be tested without a kernel: every
//! shape below is a line somebody has written, and most of the bugs in a
//! Dockerfile reader are in deciding what a line *means* rather than in
//! running it.
//!
//! Three rules that look like details and are not:
//!
//! - **A backslash continues a line**, and the comment rules interact with
//!   it: a `#` line inside a continuation is still a comment and does not
//!   end the continuation. Getting that wrong silently truncates a `RUN`.
//! - **Every instruction has a shell form and an exec form.** `RUN apt
//!   update` goes through `/bin/sh -c`; `RUN ["apt", "update"]` does not,
//!   and so does no globbing, no `&&`, no variable expansion. They are
//!   different instructions that look alike.
//! - **Unknown instructions are refused, not skipped.** A Dockerfile with
//!   `ONBUILD` in it does not do what it says here, and silently
//!   ignoring the line produces an image that is wrong in a way nobody
//!   will notice until production.

use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq)]
pub enum Instruction {
    From {
        image: String,
        alias: Option<String>,
    },
    Run {
        /// Already resolved to an argv: shell form has been wrapped.
        argv: Vec<String>,
        /// `--mount=type=cache`: `(id, target)`, a directory that
        /// outlives the step and is not part of the layer.
        caches: Vec<(String, String)>,
        /// `--network=<name>`, for this step only.
        network: Option<String>,
        /// `--mount=type=secret`: `(id, target)`, a file the step can
        /// read and the image never holds. A target of `env:NAME` is
        /// the other way a file asks for one: as that variable, in the
        /// step's environment only.
        secrets: Vec<(String, String)>,
        /// `--mount=type=bind`: `(from, source, target)`, there for the
        /// step to read and not copied into the image. From the
        /// context unless `from` names a stage or an image.
        binds: Vec<(Option<String>, String, String)>,
        /// `--mount=type=ssh`: the caller's SSH agent, for this step.
        ssh: bool,
        /// `--mount=type=tmpfs`: a path that is memory for this step,
        /// as `--tmpfs` takes it - `/path` or `/path:size=N`.
        tmpfs: Vec<String>,
    },
    Copy {
        sources: Vec<String>,
        dest: String,
        /// `--from=<stage or image>`: read from there, not the context.
        from: Option<String>,
        /// `--chown=<user>[:<group>]`, names or numbers.
        chown: Option<String>,
        /// `--chmod=<octal>`.
        chmod: Option<String>,
        /// `ADD`, which unpacks a local tar archive where COPY copies it.
        unpack: bool,
        /// Sources written in the file itself, as here-documents:
        /// `(name, contents, as written)`. Then `sources` are their
        /// names. Unless as written, a `$NAME` in the contents is
        /// replaced, as it is anywhere else in the file.
        inline: Vec<(String, String, bool)>,
        /// `ADD --checksum=sha256:…`: what a fetched file must be.
        checksum: Option<String>,
        /// `--exclude=<pattern>`: left out of what is copied, each
        /// written against the source it is beneath.
        exclude: Vec<String>,
        /// `--parents`: each source keeps the directories it was named
        /// with, beneath the destination.
        parents: bool,
    },
    /// The command that says whether the container is well, as an argv;
    /// empty for `HEALTHCHECK NONE`. Times in seconds.
    Healthcheck {
        test: Vec<String>,
        interval: u64,
        retries: u64,
    },
    StopSignal(String),
    /// An instruction for whoever builds FROM this image, kept as the
    /// text it was written as.
    OnBuild(String),
    Volume(Vec<String>),
    Env(String, String),
    Workdir(String),
    Cmd(Vec<String>),
    Entrypoint(Vec<String>),
    User(String),
    Expose(String),
    Label(String, String),
    Arg(String, Option<String>),
    /// `FROM --platform=`: what the stage just begun was asked to be
    /// for, as written - usually `$BUILDPLATFORM` or `$TARGETPLATFORM`.
    Platform(String),
}

/// A here-document: the word that ends it, what it holds, and whether
/// it was written `<<-`, which takes leading tabs off every line.
#[derive(Debug, Clone, PartialEq)]
pub struct Heredoc {
    pub word: String,
    pub body: String,
    pub strip_tabs: bool,
    /// The word was written in quotes, which means: as written, with
    /// no `$NAME` in it replaced.
    pub quoted: bool,
}

/// The here-documents a line opens, in order: each `<<WORD`, `<<-WORD`
/// or either with the word in quotes.
fn heredoc_marks(line: &str) -> Vec<(String, bool, bool)> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(at) = rest.find("<<") {
        let before = &rest[..at];
        let after = &rest[at + 2..];
        rest = after;
        // `<<<` is a here-string, which is the shell's business.
        if before.ends_with('<') || after.starts_with('<') {
            rest = after.trim_start_matches('<');
            continue;
        }
        let (strip_tabs, after) = match after.strip_prefix('-') {
            Some(a) => (true, a),
            None => (false, after),
        };
        let quoted = after.starts_with(['"', '\'']);
        let after = after.trim_start_matches(['"', '\'']);
        let word: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || "_.-".contains(*c))
            .collect();
        if !word.is_empty() {
            out.push((word, strip_tabs, quoted));
        }
    }
    out
}

/// One logical line: the instruction keyword and everything after it,
/// with continuations joined and comments removed - and, for the
/// instructions that take them, the here-documents it opens, read from
/// the lines that follow.
fn logical_lines(text: &str) -> Vec<(usize, String, Vec<Heredoc>)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start_line = 0usize;
    let mut continuing = false;
    let lines: Vec<&str> = text.lines().collect();
    let mut n = 0;

    while n < lines.len() {
        let line = lines[n].trim_end();
        let trimmed = line.trim_start();
        n += 1;

        // A comment is a comment even in the middle of a continuation,
        // and crucially does NOT end it. `RUN a \` / `# why` / `  && b`
        // is one instruction, and a reader that stops at the comment
        // silently drops the `&& b`.
        if trimmed.starts_with('#') {
            continue;
        }
        if !continuing {
            if trimmed.is_empty() {
                continue;
            }
            start_line = n;
            current.clear();
        }
        let (body, more) = match line.strip_suffix('\\') {
            Some(b) => (b, true),
            None => (line, false),
        };
        if continuing {
            current.push(' ');
            current.push_str(body.trim());
        } else {
            current.push_str(body.trim());
        }
        continuing = more;
        if !continuing && !current.trim().is_empty() {
            let keyword = current
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase();
            let mut docs = Vec::new();
            if matches!(keyword.as_str(), "RUN" | "COPY" | "ADD") {
                for (word, strip_tabs, quoted) in heredoc_marks(&current) {
                    // Everything up to a line that is the word alone -
                    // comments and blank lines included: it is not
                    // this file's text any more, it is the document's.
                    let mut body = String::new();
                    while n < lines.len() {
                        let raw = lines[n];
                        n += 1;
                        let ends = match strip_tabs {
                            true => raw.trim_start_matches('\t'),
                            false => raw,
                        };
                        if ends == word {
                            break;
                        }
                        body.push_str(raw);
                        body.push('\n');
                    }
                    docs.push(Heredoc {
                        word,
                        body,
                        strip_tabs,
                        quoted,
                    });
                }
            }
            out.push((start_line, current.clone(), docs));
            current.clear();
        }
    }
    if continuing && !current.trim().is_empty() {
        out.push((start_line, current, Vec::new()));
    }
    out
}

impl Heredoc {
    /// What it holds, as the file or script it stands for.
    fn text(&self) -> String {
        match self.strip_tabs {
            false => self.body.clone(),
            true => self
                .body
                .lines()
                .map(|l| format!("{}\n", l.trim_start_matches('\t')))
                .collect(),
        }
    }
}

/// `["a", "b"]` if it is the exec form, `None` if it is the shell form,
/// and an **error** if it was meant to be the exec form and is not valid
/// JSON.
///
/// Docker's own reader falls back to the shell form there, which turns a
/// misplaced quote into an instruction that runs something entirely
/// different and still succeeds. A line that starts with `[` was meant to
/// be a list.
fn exec_form(rest: &str) -> Result<Option<Vec<String>>> {
    let t = rest.trim();
    if !t.starts_with('[') {
        return Ok(None);
    }
    match serde_json::from_str::<Vec<String>>(t) {
        Ok(v) => Ok(Some(v)),
        Err(e) => bail!(
            "this looks like the exec form but is not valid JSON ({e}). The exec \
             form is a list of strings with double quotes: [\"/bin/sh\", \"-c\", \"...\"]. \
             Leave the brackets off for the shell form."
        ),
    }
}

/// `KEY=value` pairs, or the legacy `KEY value` form.
fn key_value(rest: &str) -> Option<(String, String)> {
    // Quotes around a value are part of the syntax, not the value, in
    // BOTH spellings. Stripping them in only one is how `ENV LANG
    // "C.UTF-8"` ends up with literal quotes inside the variable.
    let unquote = |v: &str| {
        let v = v.trim();
        v.strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(v)
            .to_owned()
    };
    let t = rest.trim();
    if let Some((k, v)) = t.split_once('=') {
        return Some((k.trim().to_owned(), unquote(v)));
    }
    let (k, v) = t.split_once(char::is_whitespace)?;
    Some((k.to_owned(), unquote(v)))
}

/// `1m30s`, `500ms`, `45` - whole seconds, rounded up so that a
/// sub-second interval is not "never wait".
fn seconds(s: &str) -> Option<u64> {
    let (mut total_ms, mut digits) = (0u64, String::new());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let n: u64 = digits.parse().ok()?;
        digits.clear();
        total_ms += match c {
            'h' => n * 3_600_000,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                n
            }
            'm' => n * 60_000,
            's' => n * 1000,
            _ => return None,
        };
    }
    if !digits.is_empty() {
        total_ms += digits.parse::<u64>().ok()? * 1000;
    }
    Some(total_ms.div_ceil(1000))
}

/// Split the `--flag=value` words off the front of an instruction.
fn leading_flags(rest: &str) -> (Vec<&str>, &str) {
    let mut flags = Vec::new();
    let mut rest = rest.trim_start();
    while rest.starts_with("--") {
        let (flag, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        flags.push(flag);
        rest = after.trim_start();
    }
    (flags, rest)
}

/// Every pair of an `ENV` or `LABEL`: `A=1 B="two words"` is two, and
/// the legacy `KEY rest of the line` is one.
fn key_values(rest: &str) -> Result<Vec<(String, String)>> {
    let first = rest.split_whitespace().next().unwrap_or("");
    if !first.contains('=') {
        return key_value(rest)
            .map(|kv| vec![kv])
            .ok_or_else(|| anyhow::anyhow!("needs KEY=value"));
    }
    crate::compose::words(rest)?
        .into_iter()
        .map(|w| {
            w.split_once('=')
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .ok_or_else(|| anyhow::anyhow!("{w:?} is not KEY=value"))
        })
        .collect()
}

pub fn parse(text: &str) -> Result<Vec<Instruction>> {
    let mut out = Vec::new();
    // What the shell form is wrapped in: `SHELL` changes it, for the
    // rest of the stage.
    let default_shell = || vec!["/bin/sh".to_owned(), "-c".to_owned()];
    let mut shell = default_shell();
    for (line_no, line, heredocs) in logical_lines(text) {
        let (word, rest) = match line.split_once(char::is_whitespace) {
            Some((w, r)) => (w, r.trim()),
            None => (line.as_str(), ""),
        };
        let keyword = word.to_ascii_uppercase();
        let at = || format!("line {line_no}");
        let wrap = |rest: &str| -> Vec<String> {
            let mut v = shell.clone();
            v.push(rest.to_owned());
            v
        };

        let instruction = match keyword.as_str() {
            "FROM" => {
                let (flags, rest) = leading_flags(rest);
                let mut platform = None;
                for f in flags {
                    match f.strip_prefix("--platform=") {
                        Some(p) => platform = Some(p.to_owned()),
                        None => bail!("{}: {f} is not a FROM option this engine knows", at()),
                    }
                }
                let mut parts = rest.split_whitespace();
                let image = parts
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("{}: FROM needs an image", at()))?
                    .to_owned();
                let alias = match (parts.next(), parts.next()) {
                    (Some(kw), Some(name)) if kw.eq_ignore_ascii_case("AS") => {
                        Some(name.to_owned())
                    }
                    (None, _) => None,
                    _ => bail!("{}: FROM takes an image, optionally `AS <name>`", at()),
                };
                shell = default_shell();
                out.push(Instruction::From { image, alias });
                match platform {
                    Some(p) => Instruction::Platform(p),
                    None => continue,
                }
            }
            "RUN" => {
                let (flags, rest) = leading_flags(rest);
                let (mut caches, mut secrets, mut network) = (Vec::new(), Vec::new(), None);
                let mut binds = Vec::new();
                let mut tmpfs = Vec::new();
                let mut ssh = false;
                for f in flags {
                    if let Some(n) = f.strip_prefix("--network=") {
                        network = Some(n.to_owned());
                    } else if let Some(m) = f.strip_prefix("--mount=") {
                        let opt = |keys: &[&str]| {
                            m.split(',')
                                .filter_map(|kv| kv.split_once('='))
                                .find(|(k, _)| keys.contains(k))
                                .map(|(_, v)| v.to_owned())
                        };
                        let target = opt(&["target", "dst", "destination"]);
                        match (opt(&["type"]).as_deref(), target) {
                            (Some("cache"), Some(t)) => {
                                caches.push((opt(&["id"]).unwrap_or_else(|| t.clone()), t));
                            }
                            (Some("secret"), target) => {
                                let id = opt(&["id"])
                                    .or_else(|| {
                                        let t = target.as_ref()?;
                                        Some(t.rsplit('/').next()?.to_owned())
                                    })
                                    .ok_or_else(|| {
                                        anyhow::anyhow!("{}: a secret mount needs an id", at())
                                    })?;
                                // `env=NAME` instead of, or as well as, a file.
                                let as_env = opt(&["env"]);
                                if let Some(var) = &as_env {
                                    secrets.push((id.clone(), format!("env:{var}")));
                                }
                                if target.is_some() || as_env.is_none() {
                                    let target =
                                        target.unwrap_or_else(|| format!("/run/secrets/{id}"));
                                    secrets.push((id, target));
                                }
                            }
                            // A bind with no type is what `--mount=target=`
                            // means. From the context only: one from a
                            // stage would need that stage mounted.
                            (Some("bind") | None, Some(t)) => {
                                let source = opt(&["source", "src"]).unwrap_or_else(|| ".".into());
                                binds.push((opt(&["from"]), source, t));
                            }
                            (Some("ssh"), _) => ssh = true,
                            (Some("tmpfs"), Some(t)) => tmpfs.push(match opt(&["size"]) {
                                Some(size) => format!("{t}:size={size}"),
                                None => t,
                            }),
                            (kind, _) => bail!(
                                "{}: RUN --mount of type {} is not implemented; \
                                 cache, secret, bind, ssh and tmpfs are",
                                at(),
                                kind.unwrap_or("bind")
                            ),
                        }
                    } else {
                        bail!("{}: {f} is not a RUN option this engine knows", at());
                    }
                }
                if rest.is_empty() {
                    bail!("{}: RUN needs a command", at());
                }
                // A here-document. Alone on the line it is the script;
                // beside a command it is that command's input, and the
                // shell that runs the line is handed it back whole, to
                // read the way it reads any other.
                let script = match heredocs.as_slice() {
                    [] => None,
                    [only]
                        if rest
                            .trim_start_matches("<<")
                            .trim_start_matches('-')
                            .trim_matches(['"', '\''])
                            == only.word =>
                    {
                        let text = only.text();
                        // One that names its own interpreter is a
                        // program, not shell text: written out, run as
                        // itself, and gone before the layer is taken.
                        match text.starts_with("#!") {
                            false => Some(text),
                            true => {
                                const END: &str = "RUSTAINER_HERE_DOCUMENT";
                                if text.contains(END) {
                                    bail!("{}: a here-document may not contain {END}", at());
                                }
                                Some(format!(
                                    "f=/.here-document-$$; cat > \"$f\" <<'{END}'\n{text}{END}\n\
                                     chmod +x \"$f\"; \"$f\"; rc=$?; rm -f \"$f\"; exit $rc"
                                ))
                            }
                        }
                    }
                    docs => {
                        let mut text = rest.to_owned();
                        for d in docs {
                            text.push('\n');
                            text.push_str(&d.body);
                            text.push_str(&d.word);
                        }
                        Some(text)
                    }
                };
                // Shell form unless it is a list. The wrapping is the
                // whole difference: `&&`, globs and redirection only work
                // because a shell is there to do them.
                Instruction::Run {
                    argv: match script {
                        Some(text) => wrap(&text),
                        None => exec_form(rest)?.unwrap_or_else(|| wrap(rest)),
                    },
                    caches,
                    network,
                    secrets,
                    binds,
                    ssh,
                    tmpfs,
                }
            }
            "COPY" | "ADD" => {
                let (flags, rest) = leading_flags(rest);
                let (mut from, mut chown, mut chmod) = (None, None, None);
                let mut checksum = None;
                let mut exclude = Vec::new();
                let mut parents = false;
                for f in flags {
                    if f == "--parents" {
                        parents = true;
                        continue;
                    }
                    if let Some(v) = f.strip_prefix("--exclude=") {
                        exclude.push(v.to_owned());
                        continue;
                    }
                    if let Some(v) = f.strip_prefix("--checksum=").filter(|_| keyword == "ADD") {
                        if !v.starts_with("sha256:") {
                            bail!("{}: --checksum is `sha256:` and the digest", at());
                        }
                        checksum = Some(v.to_owned());
                        continue;
                    }
                    if let Some(v) = f.strip_prefix("--from=") {
                        from = Some(v.to_owned());
                    } else if let Some(v) = f.strip_prefix("--chown=") {
                        chown = Some(v.to_owned());
                    } else if let Some(v) = f.strip_prefix("--chmod=") {
                        chmod = Some(v.to_owned());
                    } else if f != "--link" {
                        // --link only changes how BuildKit stores the
                        // layer, not what is in it.
                        bail!("{}: {f} is not a {keyword} option this engine knows", at());
                    }
                }
                let mut words = match exec_form(rest)? {
                    Some(list) => list,
                    None => rest.split_whitespace().map(str::to_owned).collect(),
                };
                // A here-document is a source: a file of that name,
                // holding what was written.
                let inline: Vec<(String, String, bool)> = heredocs
                    .iter()
                    .map(|d| (d.word.clone(), d.text(), d.quoted))
                    .collect();
                if !inline.is_empty() {
                    if from.is_some() {
                        bail!("{}: {keyword} --from takes no here-document", at());
                    }
                    let dest = words.pop();
                    words.retain(|w| !w.starts_with("<<"));
                    if !words.is_empty() {
                        bail!(
                            "{}: {keyword} takes here-documents or files, not both",
                            at()
                        );
                    }
                    words.extend(inline.iter().map(|(name, _, _)| name.clone()));
                    words.extend(dest);
                }
                if words.len() < 2 {
                    bail!(
                        "{}: {keyword} needs at least a source and a destination",
                        at()
                    );
                }
                let dest = words.pop().expect("checked above");
                Instruction::Copy {
                    sources: words,
                    dest,
                    from,
                    chown,
                    chmod,
                    unpack: keyword == "ADD",
                    inline,
                    checksum,
                    exclude,
                    parents,
                }
            }
            "ENV" | "LABEL" => {
                let pairs =
                    key_values(rest).map_err(|e| anyhow::anyhow!("{}: {keyword} {e}", at()))?;
                out.extend(pairs.into_iter().map(|(k, v)| match keyword.as_str() {
                    "ENV" => Instruction::Env(k, v),
                    _ => Instruction::Label(k, v),
                }));
                continue;
            }
            "ARG" => match rest.split_once('=') {
                Some((k, v)) => Instruction::Arg(k.trim().to_owned(), Some(v.trim().to_owned())),
                None if !rest.is_empty() => Instruction::Arg(rest.to_owned(), None),
                None => bail!("{}: ARG needs a name", at()),
            },
            "WORKDIR" => {
                if rest.is_empty() {
                    bail!("{}: WORKDIR needs a path", at());
                }
                Instruction::Workdir(rest.to_owned())
            }
            "USER" => {
                if rest.is_empty() {
                    bail!("{}: USER needs a name or id", at());
                }
                Instruction::User(rest.to_owned())
            }
            "EXPOSE" => Instruction::Expose(rest.to_owned()),
            "CMD" => Instruction::Cmd(exec_form(rest)?.unwrap_or_else(|| wrap(rest))),
            "ENTRYPOINT" => Instruction::Entrypoint(exec_form(rest)?.unwrap_or_else(|| wrap(rest))),
            "SHELL" => {
                shell = exec_form(rest)?.filter(|l| !l.is_empty()).ok_or_else(|| {
                    anyhow::anyhow!("{}: SHELL takes a list: [\"/bin/bash\", \"-c\"]", at())
                })?;
                continue;
            }
            "MAINTAINER" => Instruction::Label("maintainer".into(), rest.to_owned()),
            "STOPSIGNAL" => {
                if rest.is_empty() {
                    bail!("{}: STOPSIGNAL needs a signal", at());
                }
                Instruction::StopSignal(rest.to_owned())
            }
            "VOLUME" => Instruction::Volume(match exec_form(rest)? {
                Some(list) => list,
                None => rest.split_whitespace().map(str::to_owned).collect(),
            }),
            "HEALTHCHECK" => {
                let (flags, rest) = leading_flags(rest);
                let (mut interval, mut retries) = (30, 3);
                for f in flags {
                    let (k, v) = f.split_once('=').unwrap_or((f, ""));
                    let bad = || anyhow::anyhow!("{}: {f} is not a time or a count", at());
                    match k {
                        "--interval" => interval = seconds(v).ok_or_else(bad)?,
                        "--retries" => retries = v.parse().map_err(|_| bad())?,
                        // ponytail: a probe runs until it answers and a
                        // new container is `starting` until its retries
                        // run out, so these two have nothing to set.
                        "--timeout" | "--start-period" | "--start-interval" => {}
                        _ => bail!("{}: {f} is not a HEALTHCHECK option", at()),
                    }
                }
                let (word, cmd) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                let test = match word.to_ascii_uppercase().as_str() {
                    "NONE" => Vec::new(),
                    "CMD" if !cmd.trim().is_empty() => {
                        exec_form(cmd)?.unwrap_or_else(|| wrap(cmd.trim()))
                    }
                    _ => bail!("{}: HEALTHCHECK takes `CMD <command>` or `NONE`", at()),
                };
                Instruction::Healthcheck {
                    test,
                    interval,
                    retries,
                }
            }
            // Named rather than ignored. An image built from a Dockerfile
            // containing one of these does not do what the file says, and
            // skipping the line quietly is how that reaches production.
            "ONBUILD" => {
                // Read now, so a mistake in it is found by whoever wrote
                // it and not by whoever builds on the image later.
                let trigger = parse(&format!("FROM scratch\n{rest}"))
                    .map_err(|e| anyhow::anyhow!("{}: ONBUILD: {e}", at()))?;
                if trigger.len() != 2
                    || matches!(
                        trigger[1],
                        Instruction::OnBuild(_) | Instruction::From { .. }
                    )
                {
                    bail!(
                        "{}: ONBUILD takes one instruction, and not FROM or ONBUILD",
                        at()
                    );
                }
                Instruction::OnBuild(rest.to_owned())
            }
            "CROSS_BUILD" => {
                bail!(
                    "{}: {keyword} is not implemented. It is skipped by no part of \
                     this engine - an image that silently ignored it would not be \
                     the image this file describes.",
                    at()
                )
            }
            other => bail!("{}: {other:?} is not a Dockerfile instruction", at()),
        };
        out.push(instruction);
    }

    match out.first() {
        Some(Instruction::From { .. }) => {}
        Some(Instruction::Arg(..)) => {}
        _ => bail!("a Dockerfile must begin with FROM"),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_continuation_survives_a_comment_in_the_middle_of_it() {
        // The rule that silently truncates a RUN when it is missed.
        let d = parse(
            "FROM alpine\n\
             RUN apk add curl \\\n\
             # why we also need jq\n\
             && apk add jq\n",
        )
        .unwrap();
        assert_eq!(
            d[1],
            Instruction::Run {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "apk add curl && apk add jq".into()
                ],
                caches: vec![],
                network: None,
                secrets: vec![],
                binds: vec![],
                ssh: false,
                tmpfs: vec![],
            }
        );
    }

    #[test]
    fn shell_form_and_exec_form_are_different_instructions() {
        let d = parse("FROM a\nRUN echo hi && echo bye\nRUN [\"echo\", \"hi && bye\"]\n").unwrap();
        assert_eq!(
            d[1],
            Instruction::Run {
                argv: vec!["/bin/sh".into(), "-c".into(), "echo hi && echo bye".into()],
                caches: vec![],
                network: None,
                secrets: vec![],
                binds: vec![],
                ssh: false,
                tmpfs: vec![],
            }
        );
        // No shell, so `&&` is just two words inside one argument.
        assert_eq!(
            d[2],
            Instruction::Run {
                argv: vec!["echo".into(), "hi && bye".into()],
                caches: vec![],
                network: None,
                secrets: vec![],
                binds: vec![],
                ssh: false,
                tmpfs: vec![],
            }
        );
    }

    #[test]
    fn env_takes_both_spellings_and_strips_the_quotes() {
        let d = parse("FROM a\nENV TZ=UTC\nENV LANG \"C.UTF-8\"\n").unwrap();
        assert_eq!(d[1], Instruction::Env("TZ".into(), "UTC".into()));
        assert_eq!(d[2], Instruction::Env("LANG".into(), "C.UTF-8".into()));
    }

    #[test]
    fn here_documents_are_scripts_inputs_and_files() {
        let d = parse(
            "FROM a\nRUN <<EOT\necho one\n# not a comment\n\necho two\nEOT\n\
             RUN cat <<-EOF > /f\n\tx\n\tEOF\n\
             COPY <<conf.ini /etc/app/\n[a]\nb=1\nconf.ini\nRUN true\n",
        )
        .unwrap();
        let argv = |i: &Instruction| match i {
            Instruction::Run { argv, .. } => argv[2].clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!(argv(&d[1]), "echo one\n# not a comment\n\necho two\n");
        assert_eq!(argv(&d[2]), "cat <<-EOF > /f\n\tx\nEOF");
        assert!(
            matches!(&d[3], Instruction::Copy { sources, dest, inline, .. }
            if sources == &["conf.ini"] && dest == "/etc/app/"
                && inline == &[("conf.ini".to_owned(), "[a]\nb=1\n".to_owned(), false)])
        );
        assert_eq!(argv(&d[4]), "true");
        let program =
            argv(&parse("FROM a\nRUN <<EOT\n#!/usr/bin/python\nprint(1)\nEOT\n").unwrap()[1]);
        assert!(program.contains(
            "<<'RUSTAINER_HERE_DOCUMENT'\n#!/usr/bin/python\nprint(1)\nRUSTAINER_HERE_DOCUMENT\n"
        ));
        assert!(program.ends_with("exit $rc"));
        // `<<<` is the shell's here-string, and none of this.
        assert_eq!(
            argv(&parse("FROM a\nRUN cat <<<hi\n").unwrap()[1]),
            "cat <<<hi"
        );
    }

    #[test]
    fn add_takes_a_checksum_and_copy_does_not() {
        let d = parse("FROM a\nADD --checksum=sha256:ab https://x/y /y\n").unwrap();
        assert!(matches!(&d[1], Instruction::Copy { checksum: Some(c), .. } if c == "sha256:ab"));
        assert!(parse("FROM a\nADD --checksum=md5:ab https://x/y /y\n").is_err());
        assert!(parse("FROM a\nCOPY --checksum=sha256:ab y /y\n").is_err());
    }

    #[test]
    fn from_takes_a_platform() {
        let d = parse("FROM --platform=$BUILDPLATFORM golang AS build\n").unwrap();
        assert!(
            matches!(&d[0], Instruction::From { image, alias } if image == "golang" && alias.as_deref() == Some("build"))
        );
        assert_eq!(d[1], Instruction::Platform("$BUILDPLATFORM".into()));
        assert!(parse("FROM --pull golang\n").is_err());
    }

    #[test]
    fn copy_takes_several_sources_and_the_last_word_is_the_destination() {
        let d = parse("FROM a\nCOPY a.txt b.txt /dst/\n").unwrap();
        assert_eq!(
            d[1],
            Instruction::Copy {
                sources: vec!["a.txt".into(), "b.txt".into()],
                dest: "/dst/".into(),
                from: None,
                chown: None,
                chmod: None,
                unpack: false,
                inline: Vec::new(),
                checksum: None,
                exclude: Vec::new(),
                parents: false,
            }
        );
    }

    #[test]
    fn instructions_we_do_not_implement_are_refused_by_name() {
        // Not skipped. An image that quietly ignored HEALTHCHECK is not
        // the image the file describes.
        for line in ["CROSS_BUILD x", "RUN --mount=type=nfs,target=/x true"] {
            let e = parse(&format!("FROM a\n{line}\n")).unwrap_err().to_string();
            assert!(e.contains("not implemented"), "{line}: {e}");
        }
        let d = parse(
            "FROM a\nONBUILD COPY . /app\nRUN --mount=type=bind,source=req.txt,target=/r.txt true\n",
        )
        .unwrap();
        assert_eq!(d[1], Instruction::OnBuild("COPY . /app".into()));
        assert!(matches!(&d[2], Instruction::Run { binds, .. }
            if binds == &[(None, "req.txt".to_owned(), "/r.txt".to_owned())]));
        assert!(parse("FROM a\nONBUILD FROM b\n").is_err());
        assert!(parse("FROM a\nONBUILD FROB\n").is_err());
        let e = parse("FROM a\nFROB x\n").unwrap_err().to_string();
        assert!(e.contains("not a Dockerfile instruction"), "{e}");
    }

    #[test]
    fn the_rest_of_the_language() {
        let d = parse(
            "FROM a\n\
             SHELL [\"/bin/bash\", \"-c\"]\n\
             RUN --mount=type=cache,target=/root/.cache --network=none pip install x\n\
             COPY --chown=app:app --chmod=755 --link run.sh /usr/bin/\n\
             HEALTHCHECK --interval=1m30s --timeout=3s --retries=5 CMD curl -f localhost\n\
             HEALTHCHECK NONE\n\
             VOLUME /data /logs\n\
             STOPSIGNAL SIGQUIT\n\
             MAINTAINER someone\n\
             FROM b\n\
             RUN true\n",
        )
        .unwrap();
        assert_eq!(
            d[1],
            Instruction::Run {
                argv: vec!["/bin/bash".into(), "-c".into(), "pip install x".into()],
                caches: vec![("/root/.cache".into(), "/root/.cache".into())],
                network: Some("none".into()),
                secrets: vec![],
                binds: vec![],
                ssh: false,
                tmpfs: vec![],
            }
        );
        assert!(
            matches!(&d[2], Instruction::Copy { chown: Some(o), chmod: Some(m), unpack: false, .. } if o == "app:app" && m == "755")
        );
        assert_eq!(
            d[3],
            Instruction::Healthcheck {
                test: vec!["/bin/bash".into(), "-c".into(), "curl -f localhost".into()],
                interval: 90,
                retries: 5,
            }
        );
        assert!(matches!(&d[4], Instruction::Healthcheck { test, .. } if test.is_empty()));
        assert_eq!(
            d[5],
            Instruction::Volume(vec!["/data".into(), "/logs".into()])
        );
        assert_eq!(d[6], Instruction::StopSignal("SIGQUIT".into()));
        assert_eq!(
            d[7],
            Instruction::Label("maintainer".into(), "someone".into())
        );
        // SHELL lasts for its stage, not the file.
        assert!(matches!(&d[9], Instruction::Run { argv, .. } if argv[0] == "/bin/sh"));
        assert_eq!(seconds("500ms"), Some(1));
        assert_eq!(seconds("2h"), Some(7200));
        assert_eq!(seconds("soon"), None);
    }

    #[test]
    fn one_env_may_set_several_variables() {
        // The form most real files use, and one that used to give a
        // single variable whose value was the rest of the line.
        let d = parse(
            "FROM a\nENV A=1 \\\n    B=\"two words\" \\\n    PATH=/x:$PATH\n\
             LABEL org.x=y  z=w\n\
             RUN --mount=type=secret,id=npm,target=/root/.npmrc --mount=type=secret,id=tok npm ci\n\
             RUN --mount=type=secret,id=sentry,env=SENTRY_AUTH_TOKEN npm run build\n",
        )
        .unwrap();
        assert_eq!(d[1], Instruction::Env("A".into(), "1".into()));
        assert_eq!(d[2], Instruction::Env("B".into(), "two words".into()));
        assert_eq!(d[3], Instruction::Env("PATH".into(), "/x:$PATH".into()));
        assert_eq!(d[5], Instruction::Label("z".into(), "w".into()));
        assert!(matches!(&d[6], Instruction::Run { secrets, .. }
            if secrets == &[("npm".to_owned(), "/root/.npmrc".to_owned()),
                            ("tok".to_owned(), "/run/secrets/tok".to_owned())]));
        assert!(matches!(&d[7], Instruction::Run { secrets, .. }
            if secrets == &[("sentry".to_owned(), "env:SENTRY_AUTH_TOKEN".to_owned())]));
    }

    #[test]
    fn a_bracketed_line_that_is_not_json_is_an_error() {
        // Docker falls back to the shell form here, which turns a
        // misplaced quote into an instruction that runs something else
        // entirely and still succeeds.
        let e = parse("FROM a\nCMD [\"sh\", \"-c\", \"echo \\$X\"]\n")
            .unwrap_err()
            .to_string();
        assert!(e.contains("exec form"), "{e}");
    }

    #[test]
    fn a_file_that_does_not_start_with_from_is_refused() {
        assert!(parse("RUN true\n").is_err());
        // ARG before FROM is legal and common, for the base image's tag.
        assert!(parse("ARG V=3.21\nFROM alpine:${V}\n").is_ok());
    }

    #[test]
    fn errors_name_the_line() {
        let e = parse("FROM a\n\n\nRUN\n").unwrap_err().to_string();
        assert!(e.contains("line 4"), "{e}");
    }

    #[test]
    fn a_trailing_continuation_is_not_lost() {
        // `RUN x \` as the last line is malformed, but dropping it
        // silently is worse than building it.
        let d = parse("FROM a\nRUN echo hi \\\n").unwrap();
        assert_eq!(d.len(), 2);
    }
}
