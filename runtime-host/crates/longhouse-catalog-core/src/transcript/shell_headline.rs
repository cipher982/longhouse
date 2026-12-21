//! The short label for a shell command nobody described: which program it runs
//! and on what. `python3 (inline script)`, `cube: docker ps`, `git log --oneline`.
//!
//! The full command stays in `tool_target`, one hover or tap away, so this only
//! has to say what the call is. It reads the source text rather than running a
//! shell grammar: anything it cannot place falls back to the first line.

const HEADLINE_CHARS: usize = 80;
/// `ssh host 'sudo bash -c "..."'` is three commands deep; nothing real is deeper.
const MAX_NESTING: usize = 4;

/// Setup that says nothing about what a command line is for.
const SETUP: &[&str] = &[
    ".", ":", "break", "cd", "continue", "declare", "export", "local", "popd", "pushd", "return",
    "set", "shopt", "sleep", "source", "trap", "true", "ulimit", "umask", "unset", "wait",
];
/// Worth naming only when nothing else in the line is.
const MINOR: &[&str] = &[
    "[", "[[", "case", "date", "echo", "exit", "for", "hostname", "mkdir", "printf", "pwd", "read",
    "test",
];
const KEYWORDS: &[&str] = &[
    "do", "done", "elif", "else", "esac", "fi", "if", "then", "until", "while", "!", "{", "}",
];
const INTERPRETERS: &[&str] = &[
    "bash", "bun", "node", "perl", "python", "python3", "ruby", "sh", "zsh",
];
const SSH_OPTIONS_WITH_VALUES: &str = "BbcDEeFIiJLlmOopQRSWw";

pub(super) fn shell_headline(command: &str) -> Option<String> {
    let headline = headline(command, 0).or_else(|| first_line(command))?;
    Some(clip(&headline, HEADLINE_CHARS))
}

/// Cut at a word boundary, unless that would lose most of the text.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max - 1).collect();
    let cut = head
        .rfind(' ')
        .filter(|&at| at > head.len() / 2)
        .unwrap_or(head.len());
    format!("{}…", head[..cut].trim_end())
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())
}

fn headline(source: &str, depth: usize) -> Option<String> {
    if depth > MAX_NESTING {
        return None;
    }
    let mut minor = None;
    let mut piped_script = false;
    for command in simple_commands(source) {
        let words = strip_prefixes(&command.words);
        let Some(program) = words.first() else {
            continue;
        };
        if SETUP.contains(program) {
            continue;
        }
        if MINOR.contains(program) {
            minor = minor.or(Some(words.join(" ")));
            continue;
        }
        if words == ["cat"] && command.heredoc {
            match command.output {
                Some(file) => return Some(format!("cat > {}", short_path(file))),
                // `cat <<EOF | ssh host python3 -`: the script feeds what follows.
                None => piped_script = true,
            }
            minor = minor.or(Some("cat (inline text)".to_string()));
            continue;
        }
        return Some(describe(words, command.heredoc || piped_script, depth));
    }
    minor
}

struct SimpleCommand<'a> {
    words: Vec<&'a str>,
    heredoc: bool,
    output: Option<&'a str>,
}

/// Words that run another command: drop them and name the command they run.
fn strip_prefixes<'a, 'b>(mut words: &'b [&'a str]) -> &'b [&'a str] {
    loop {
        let Some(first) = words.first() else {
            return words;
        };
        let skip = match *first {
            word if is_noise(word) => 1,
            "command" | "env" | "exec" | "nohup" | "sudo" | "time" | "timeout" => {
                1 + leading_options(&words[1..])
            }
            _ => return words,
        };
        // `sudo` or `env` alone is the command.
        if words.len() <= skip && !is_noise(first) {
            return words;
        }
        words = &words[skip..];
    }
}

fn is_noise(word: &str) -> bool {
    KEYWORDS.contains(&word) || is_assignment(word) || word.ends_with("()")
}

/// Options, a user after `-u`, and `timeout`'s durations.
fn leading_options(words: &[&str]) -> usize {
    let mut at = 0;
    while let Some(word) = words.get(at) {
        at += match *word {
            "-u" | "-g" => 2,
            word if word.starts_with(|c: char| c == '-' || c.is_ascii_digit()) => 1,
            _ => break,
        };
    }
    at.min(words.len())
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.trim_end_matches('+');
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '[' | ']'))
    })
}

fn describe(words: &[&str], heredoc: bool, depth: usize) -> String {
    let program = basename(words[0]);
    let args = &words[1..];
    if program == "ssh" {
        if let Some(text) = describe_ssh(args, heredoc, depth) {
            return text;
        }
    }
    if let Some(text) = describe_inline_script(words, heredoc, depth) {
        return text;
    }
    let mut parts = vec![program.to_string()];
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        // Where git runs is the session's business, not the command's.
        if program == "git" && parts.len() == 1 && *arg == "-C" {
            rest.next();
            continue;
        }
        parts.push(short_path(arg));
    }
    parts
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `python3 - <<EOF`, `uv run python -c "..."`: the source is not a label.
fn describe_inline_script(words: &[&str], heredoc: bool, depth: usize) -> Option<String> {
    let at = words
        .iter()
        .position(|word| INTERPRETERS.contains(&basename(word)))?;
    let options = &words[at + 1..];
    let inline = options
        .iter()
        .take_while(|arg| arg.starts_with('-'))
        .position(|arg| matches!(*arg, "-" | "-c" | "-lc" | "-e"));
    if inline.is_none() && !(heredoc && options.is_empty()) {
        return None;
    }
    let is_shell = matches!(basename(words[at]), "bash" | "sh" | "zsh");
    let script = inline
        .and_then(|flag| options.get(flag + 1))
        .filter(|_| is_shell);
    script
        .and_then(|script| headline(unquote(script), depth + 1))
        .or_else(|| {
            let mut parts: Vec<&str> = words[..=at].to_vec();
            parts[0] = basename(parts[0]);
            parts.push("(inline script)");
            Some(parts.join(" "))
        })
}

fn describe_ssh(args: &[&str], heredoc: bool, depth: usize) -> Option<String> {
    let mut at = 0;
    while let Some(option) = args.get(at).and_then(|arg| arg.strip_prefix('-')) {
        let takes_value = option.len() == 1 && SSH_OPTIONS_WITH_VALUES.contains(option);
        at += if takes_value { 2 } else { 1 };
    }
    let target = unquote(args.get(at)?);
    let host = target.rsplit('@').next().unwrap_or(target);
    let remote = &args[at + 1..];
    let inner = match remote {
        [] if heredoc => Some("(inline script)".to_string()),
        [] => return Some(format!("ssh {host}")),
        [script] => headline(unquote(script), depth + 1),
        words if heredoc => Some(describe(strip_prefixes(words), true, depth + 1)),
        words => headline(&words.join(" "), depth + 1),
    };
    Some(format!(
        "{host}: {}",
        inner.or_else(|| first_line(&remote.join(" ")))?
    ))
}

fn basename(word: &str) -> &str {
    match word.rsplit('/').next() {
        Some(base) if !base.is_empty() && !word.contains(['"', '\'', '$', '`']) => base,
        _ => word,
    }
}

/// `/a/long/way/to/file.rs` is `…/to/file.rs`.
fn short_path(word: &str) -> String {
    let is_path =
        (word.starts_with('/') || word.starts_with("~/")) && !word.contains(['"', '\'', '`', '(']);
    let parts: Vec<&str> = word.split('/').filter(|part| !part.is_empty()).collect();
    if is_path && parts.len() > 3 {
        format!("…/{}", parts[parts.len() - 2..].join("/"))
    } else {
        word.to_string()
    }
}

fn unquote(word: &str) -> &str {
    ["'", "\""]
        .iter()
        .find_map(|quote| word.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(word)
}

/// Split into simple commands, dropping comments, redirections and heredoc bodies.
/// Each word keeps its quotes, and a quoted or substituted span never splits.
fn simple_commands(source: &str) -> Vec<SimpleCommand<'_>> {
    let bytes = source.as_bytes();
    let mut commands = Vec::new();
    let mut words: Vec<&str> = Vec::new();
    let mut heredoc = false;
    let mut output = None;
    let mut pending: Vec<&str> = Vec::new();
    let mut subshells = 0;
    let mut i = 0;
    macro_rules! end_command {
        () => {
            if !words.is_empty() {
                commands.push(SimpleCommand {
                    words: std::mem::take(&mut words),
                    heredoc: std::mem::take(&mut heredoc),
                    output: output.take(),
                });
            }
        };
    }
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\\' if bytes.get(i + 1) == Some(&b'\n') => i += 2,
            b'#' => i = line_end(source, i),
            b'\n' => {
                end_command!();
                i += 1;
                for delimiter in pending.drain(..) {
                    i = heredoc_end(source, i, delimiter);
                }
            }
            b'&' if bytes.get(i + 1) == Some(&b'>') => {
                i = word_end(source, skip_blanks(bytes, i + 2))
            }
            // `pattern)` in a `case`: not a command.
            b')' if subshells == 0 => {
                words.clear();
                i += 1;
            }
            b';' | b'(' | b')' | b'|' | b'&' => {
                match bytes[i] {
                    b'(' => subshells += 1,
                    b')' => subshells -= 1,
                    _ => {}
                }
                end_command!();
                i += 1;
            }
            b'<' if source[i..].starts_with("<<") && !source[i..].starts_with("<<<") => {
                let start =
                    skip_blanks(bytes, i + 2 + usize::from(bytes.get(i + 2) == Some(&b'-')));
                i = word_end(source, start).max(start);
                pending.push(unquote(&source[start..i]));
                heredoc = true;
            }
            b'<' | b'>' => {
                let is_output = bytes[i] == b'>';
                while matches!(bytes.get(i), Some(b'<' | b'>' | b'&' | b'|')) {
                    i += 1;
                }
                let start = skip_blanks(bytes, i);
                i = word_end(source, start);
                if is_output {
                    output = Some(&source[start..i]);
                }
            }
            _ => {
                let end = word_end(source, i);
                let word = &source[i..end];
                // `2>/dev/null`: the digit belongs to the redirection.
                let is_descriptor = matches!(bytes.get(end), Some(b'<' | b'>'))
                    && word.bytes().all(|b| b.is_ascii_digit());
                if !is_descriptor {
                    words.push(word);
                }
                i = end;
            }
        }
    }
    end_command!();
    commands
}

fn skip_blanks(bytes: &[u8], mut i: usize) -> usize {
    while matches!(bytes.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    i
}

fn line_end(source: &str, from: usize) -> usize {
    source[from..]
        .find('\n')
        .map_or(source.len(), |at| from + at)
}

/// Past the line that holds only `delimiter`, or the end when it never comes.
fn heredoc_end(source: &str, from: usize, delimiter: &str) -> usize {
    let mut at = from;
    while at < source.len() {
        let end = line_end(source, at);
        let next = (end + 1).min(source.len());
        if source[at..end].trim() == delimiter {
            return next;
        }
        at = next;
    }
    source.len()
}

/// End of the word starting at `i`. Always a char boundary: it stops only at
/// ASCII bytes or the end.
fn word_end(source: &str, mut i: usize) -> usize {
    let bytes = source.as_bytes();
    let start = i;
    while i < bytes.len() {
        i = match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'<' | b'>' | b')' => return i,
            // `f(x)` or `a=(x y)`; a word never starts with a subshell.
            b'(' if i == start => return i,
            b'(' => skip_parens(bytes, i + 1),
            b'\\' => i + 2,
            b'\'' => skip_until(bytes, i + 1, b'\''),
            b'`' => skip_until(bytes, i + 1, b'`'),
            b'"' => skip_double_quotes(bytes, i + 1),
            _ => i + 1,
        };
    }
    source.len()
}

fn skip_until(bytes: &[u8], from: usize, close: u8) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|&b| b == close)
        .map_or(bytes.len(), |at| from + at + 1)
}

fn skip_double_quotes(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        i = match bytes[i] {
            b'"' => return i + 1,
            b'\\' => i + 2,
            b'$' if bytes.get(i + 1) == Some(&b'(') => skip_parens(bytes, i + 2),
            _ => i + 1,
        };
    }
    bytes.len()
}

fn skip_parens(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1;
    while i < bytes.len() {
        i = match bytes[i] {
            b'(' => {
                depth += 1;
                i + 1
            }
            b')' if depth == 1 => return i + 1,
            b')' => {
                depth -= 1;
                i + 1
            }
            b'\\' => i + 2,
            b'\'' => skip_until(bytes, i + 1, b'\''),
            // Nested double quotes hold their own substitutions, but a flat scan
            // is enough to find the closing parenthesis.
            b'"' => skip_until(bytes, i + 1, b'"'),
            _ => i + 1,
        };
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::shell_headline;

    fn label(command: &str) -> String {
        shell_headline(command).expect("a command has a headline")
    }

    #[test]
    fn names_the_program_past_the_setup() {
        assert_eq!(
            label("cd /repo && git status --short"),
            "git status --short"
        );
        assert_eq!(
            label("cd /repo\nexport A=1; set -euo pipefail\ncargo test"),
            "cargo test"
        );
        assert_eq!(
            label("# why\nFOO=$(date +%s; echo hi) BAR='a b' make ship"),
            "make ship"
        );
        assert_eq!(label("x=$(ls | wc -l)\npython3 run.py"), "python3 run.py");
        assert_eq!(label("echo '=== a; b ==='; ls src | head -5"), "ls src");
        assert_eq!(label("for f in a b; do wc -l $f; done"), "wc -l $f");
        assert_eq!(label("if [ -f x ]; then cat x; fi"), "cat x");
        assert_eq!(
            label("while ! curl -s localhost; do sleep 1; done"),
            "curl -s localhost"
        );
        assert_eq!(label("case $x in\n a*) make a;;\nesac"), "make a");
        assert_eq!(label("(cd web && bun test)"), "bun test");
        assert_eq!(
            label("retry() { \"$@\" || true; }\nsudo -u me make"),
            "\"$@\""
        );
        assert_eq!(label("sudo -n timeout 30 docker ps"), "docker ps");
        assert_eq!(label("timeout -k 5 30 docker ps"), "docker ps");
    }

    #[test]
    fn keeps_setup_when_it_is_all_there_is() {
        assert_eq!(label("cd /repo"), "cd /repo");
        assert_eq!(label("sleep 30"), "sleep 30");
        assert_eq!(label("echo done"), "echo done");
        assert_eq!(label("hostname; date -u"), "hostname");
        assert_eq!(label("hostname; df -h"), "df -h");
        assert_eq!(label("cd /repo; echo hi"), "echo hi");
        assert_eq!(shell_headline(" \n "), None);
    }

    #[test]
    fn names_the_host_and_the_remote_command() {
        assert_eq!(
            label("ssh -o BatchMode=yes -p 22 me@box 'cd /srv && docker ps -a'"),
            "box: docker ps -a"
        );
        assert_eq!(label("ssh box uptime -p"), "box: uptime -p");
        assert_eq!(
            label("ssh box 'sudo bash -c \"systemctl status web\"'"),
            "box: systemctl status web"
        );
        assert_eq!(label("ssh box"), "ssh box");
        assert_eq!(label("ssh box 'bash -s' <<'EOF'\nls\nEOF"), "box: bash -s");
        assert_eq!(
            label("ssh box python3 - <<'EOF'\nimport os\nEOF"),
            "box: python3 (inline script)"
        );
    }

    #[test]
    fn an_inline_script_is_not_its_source() {
        assert_eq!(
            label("python3 - <<'EOF'\nimport os; print(1)\nEOF\nls"),
            "python3 (inline script)"
        );
        assert_eq!(label("python3 <<EOF\nx\nEOF"), "python3 (inline script)");
        assert_eq!(
            label("uv run python - <<EOF\nx\nEOF"),
            "uv run python (inline script)"
        );
        assert_eq!(
            label("uv run --with x python -c \"import x\""),
            "uv run --with x python (inline script)"
        );
        assert_eq!(label("python3 tool.py -c 3"), "python3 tool.py -c 3");
        assert_eq!(
            label("cat <<'EOF' | ssh box 'python3 -'\nimport os\nEOF"),
            "box: python3 (inline script)"
        );
        assert_eq!(label("node -e \"console.log(1)\""), "node (inline script)");
        assert_eq!(label("bash -lc 'cd x; make test'"), "make test");
        assert_eq!(
            label("cat <<'EOF' > a.txt\nbody && more\nEOF\nmake check"),
            "cat > a.txt"
        );
    }

    #[test]
    fn drops_redirections_and_long_paths() {
        assert_eq!(label("ls -la /tmp 2>/dev/null >&2"), "ls -la /tmp");
        assert_eq!(label("make x &> log.txt"), "make x");
        assert_eq!(
            label("/usr/local/bin/tool /home/me/git/repo/src/main.rs"),
            "tool …/src/main.rs"
        );
        assert_eq!(
            label("git -C /home/me/git/repo log --oneline"),
            "git log --oneline"
        );
    }

    #[test]
    fn stays_short_and_survives_anything() {
        let long = label(&format!("grep {}", "word ".repeat(60)));
        assert!(
            long.chars().count() <= 80 && long.ends_with("word…"),
            "{long}"
        );
        for odd in [
            "'open",
            "\"$(",
            "a \\",
            "é && 'ü",
            "<<",
            "cat <<",
            "ssh",
            "ssh -o",
            "sudo",
            "`",
            "x=(",
            ">",
            "bash -c",
            "ü<<é\né",
        ] {
            let _ = shell_headline(odd);
        }
    }
}
