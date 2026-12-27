//! Studio's console output, reduced to what an agent asked for.

const MAX_LINES: usize = 200;
const MAX_STACK_FRAMES: usize = 32;

/// `errors`, `warnings` (with the errors) or `all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Filter {
    Errors,
    Warnings,
    All,
}

impl Filter {
    /// Anything unknown means errors.
    pub(crate) fn named(name: Option<&str>) -> Self {
        match name {
            Some("all") => Self::All,
            Some("warnings") => Self::Warnings,
            _ => Self::Errors,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Errors => "errors",
            Self::Warnings => "warnings",
            Self::All => "all",
        }
    }

    fn wants(self, lower: &str) -> bool {
        const ERRORS: [&str; 5] = ["error", "exception", "failed", "stack end", "attempt to"];
        self == Self::All
            || (self == Self::Warnings && lower.contains("warn"))
            || ERRORS.iter().any(|sign| lower.contains(sign))
    }

    /// The lines that this asks for. Each error keeps the `Stack Begin .. Stack End` block after it,
    /// and repeats of the same error and stack are counted.
    pub(crate) fn apply(self, raw: &str) -> Vec<String> {
        let mut unique: Vec<(Vec<&str>, usize)> = Vec::new();
        for block in self.blocks(raw) {
            match unique.iter_mut().find(|(known, _)| *known == block) {
                Some((_, count)) => *count += 1,
                None => unique.push((block, 1)),
            }
        }
        let mut out = Vec::new();
        for (lines, count) in unique {
            let mut lines = lines.into_iter().map(str::to_owned);
            if let Some(first) = lines.next() {
                out.push(match count {
                    1 => first,
                    _ => format!("{first} (x{count})"),
                });
            }
            out.extend(lines);
        }
        if out.len() > MAX_LINES {
            let omitted = out.len() - MAX_LINES;
            out.truncate(MAX_LINES);
            out.push(format!("... ({omitted} more console lines omitted)"));
        }
        out
    }

    /// The wanted lines, each with the stack after it.
    fn blocks(self, raw: &str) -> Vec<Vec<&str>> {
        let mut blocks: Vec<Vec<&str>> = Vec::new();
        // The line before this one, and whether it is the last block.
        let mut before: Option<(&str, bool)> = None;
        let lines = raw.lines().map(str::trim);
        let mut lines = lines.filter(|line| !line.is_empty()).peekable();
        while let Some(line) = lines.next() {
            let lower = line.to_ascii_lowercase();
            if !begins_stack(line) {
                let wanted = self.wants(&lower);
                if wanted {
                    blocks.push(vec![line]);
                }
                before = Some((line, wanted));
                continue;
            }
            // The message of an `error("...")` may not have the word "error" in it, and is only
            // recognised by its stack.
            let mut block = match before.take() {
                Some((_, true)) => blocks.pop().unwrap_or_default(),
                Some((message, false)) => vec![message],
                None => Vec::new(),
            };
            block.push(line);
            for _ in 0..MAX_STACK_FRAMES {
                let Some(frame) = lines.next_if(|line| !begins_stack(line)) else {
                    break;
                };
                block.push(frame);
                if frame.to_ascii_lowercase().contains("stack end") {
                    break;
                }
            }
            blocks.push(block);
        }
        blocks
    }
}

fn begins_stack(line: &str) -> bool {
    line.to_ascii_lowercase().contains("stack begin")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_filtered_and_repeats_are_counted() {
        let raw =
            "Info: Booted\nWarn: Slow load\nError: Nil value\nError: Nil value\nError: Nil value\n";
        assert_eq!(Filter::Errors.apply(raw), ["Error: Nil value (x3)"]);
        assert_eq!(
            Filter::Warnings.apply(raw),
            ["Warn: Slow load", "Error: Nil value (x3)"]
        );
        assert_eq!(
            Filter::All.apply(raw),
            ["Info: Booted", "Warn: Slow load", "Error: Nil value (x3)"]
        );
    }

    #[test]
    fn an_error_keeps_its_own_stack() {
        let failure =
            "Health:42: player health invalid\nStack Begin\nScript 'Health', Line 42\nStack End\n";
        let raw = format!("Error: First failure\nInfo: Unrelated log\n{failure}{failure}");
        assert_eq!(
            Filter::Errors.apply(&raw),
            [
                "Error: First failure",
                "Health:42: player health invalid (x2)",
                "Stack Begin",
                "Script 'Health', Line 42",
                "Stack End",
            ]
        );
    }

    #[test]
    fn a_stack_without_an_end_takes_only_so_much() {
        let raw = format!("oops\nStack Begin\n{}", "frame\n".repeat(100));
        assert_eq!(Filter::Errors.apply(&raw).len(), 2 + MAX_STACK_FRAMES);
    }

    #[test]
    fn endless_output_is_cut() {
        let raw: Vec<String> = (0..500).map(|i| format!("Error {i}")).collect();
        let lines = Filter::Errors.apply(&raw.join("\n"));
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert_eq!(lines[MAX_LINES], "... (300 more console lines omitted)");
    }
}
