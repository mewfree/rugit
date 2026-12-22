//! Cutting unified diffs into patches `git apply` accepts.

use std::collections::HashSet;
use std::fmt::Write as _;

/// A diff split into lines, with the index of each `@@` hunk header.
struct Hunks<'a> {
    lines: Vec<&'a str>,
    starts: Vec<usize>,
}

impl<'a> Hunks<'a> {
    /// `None` when the diff has no hunks.
    fn parse(diff: &'a str) -> Option<Self> {
        // Not `lines()`: that drops the `\r` of CRLF files, and git then rejects the patch.
        let lines: Vec<&str> = diff.split_terminator('\n').collect();
        let starts: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.starts_with("@@"))
            .map(|(i, _)| i)
            .collect();
        (!starts.is_empty()).then_some(Self { lines, starts })
    }

    /// Everything before the first hunk (`diff --git`, `---`, `+++`, …).
    fn file_header(&self) -> &[&'a str] {
        &self.lines[..self.starts[0]]
    }

    /// Hunk `index`, starting with its `@@` line.
    fn hunk(&self, index: usize) -> Option<&[&'a str]> {
        let start = *self.starts.get(index)?;
        let end = self.starts.get(index + 1).copied().unwrap_or(self.lines.len());
        Some(&self.lines[start..end])
    }
}

/// Rewrite a new-file/deleted-file header as an ordinary modification.
fn modification_header(header: &[&str]) -> Vec<String> {
    let path = header.iter().find_map(|l| {
        l.strip_prefix("+++ b/").or_else(|| l.strip_prefix("--- a/"))
    });
    header
        .iter()
        .filter(|l| {
            !l.starts_with("new file mode") && !l.starts_with("deleted file mode") && !l.starts_with("index ")
        })
        .map(|l| match (*l, path) {
            ("--- /dev/null", Some(p)) => format!("--- a/{p}"),
            ("+++ /dev/null", Some(p)) => format!("+++ b/{p}"),
            _ => l.to_string(),
        })
        .collect()
}

fn push_lines<S: AsRef<str>>(out: &mut String, lines: &[S]) {
    for line in lines {
        out.push_str(line.as_ref());
        out.push('\n');
    }
}

/// Parse `@@ -old_start[,count] +new_start[,count] @@` into (old_start, new_start).
fn parse_hunk_starts(header: &str) -> Option<(u32, u32)> {
    let inner = header.strip_prefix("@@ ")?;
    let (old_part, rest) = inner.split_once(' ')?;
    let (new_part, _) = rest.split_once(' ')?;
    let start = |part: &str, sign: char| -> Option<u32> {
        part.strip_prefix(sign)?.split(',').next()?.parse().ok()
    };
    Some((start(old_part, '-')?, start(new_part, '+')?))
}

/// Whether a diff body line is an addition or removal.
pub fn is_change(line: &str) -> bool {
    line.starts_with(['+', '-'])
}

/// Where a hunk cut out of its diff really starts in the file it is applied to.
///
/// The `+` start assumes the hunks above are applied too, but here they aren't,
/// and git looks at that line first: with repetitive content it would match
/// there and patch the wrong place. The side being patched has the right line.
fn standalone_start((old_start, new_start): (u32, u32), reverse: bool) -> u32 {
    let (base, other) = if reverse { (new_start, old_start) } else { (old_start, new_start) };
    if base == 0 { other } else { base }
}

/// One hunk of `diff` as a complete patch (file header + hunk), to be applied
/// on its own, in reverse if `reverse` is set.
pub fn hunk_patch(diff: &str, hunk_index: usize, reverse: bool) -> Option<String> {
    let hunks = Hunks::parse(diff)?;
    let (header, body) = hunks.hunk(hunk_index)?.split_first()?;
    let starts = parse_hunk_starts(header)?;

    let mut patch = String::new();
    push_lines(&mut patch, hunks.file_header());
    if starts.0 == 0 || starts.1 == 0 {
        // A new or deleted file: its only hunk, and git insists on the 0.
        push_lines(&mut patch, &[header]);
    } else {
        push_hunk_header(&mut patch, standalone_start(starts, reverse), body);
    }
    push_lines(&mut patch, body);
    Some(patch)
}

fn push_hunk_header<S: AsRef<str>>(out: &mut String, start: u32, body: &[S]) {
    let count = |side: char| body.iter().filter(|l| l.as_ref().starts_with([' ', side])).count();
    let _ = writeln!(out, "@@ -{start},{} +{start},{} @@", count('-'), count('+'));
}

/// A patch applying only the selected `+`/`-` lines of one hunk.
/// `selected` holds indices into the hunk body (the lines after `@@`).
///
/// The patch applies to the side that still has the unselected changes'
/// "before" state. Staging (`reverse=false`) applies to the index, which holds
/// the `-` lines but not the `+` lines: unselected `-` become context and
/// unselected `+` are dropped. Unstaging or discarding (`reverse=true`) applies
/// in reverse to a side holding the `+` lines, so the roles swap.
///
/// `None` if no selected index is a change line.
pub fn lines_patch(
    diff: &str,
    hunk_index: usize,
    selected: &HashSet<usize>,
    reverse: bool,
) -> Option<String> {
    let hunks = Hunks::parse(diff)?;
    let (header, body) = hunks.hunk(hunk_index)?.split_first()?;
    let start = standalone_start(parse_hunk_starts(header)?, reverse);
    let (as_context, dropped) = if reverse { ('+', '-') } else { ('-', '+') };

    let mut new_body: Vec<String> = Vec::with_capacity(body.len());
    let mut has_selected = false;
    for (i, &line) in body.iter().enumerate() {
        if is_change(line) && selected.contains(&i) {
            has_selected = true;
            new_body.push(line.to_string());
        } else if let Some(rest) = line.strip_prefix(as_context) {
            new_body.push(format!(" {rest}"));
        } else if !line.starts_with(dropped) {
            new_body.push(line.to_string());
        }
    }
    if !has_selected {
        return None;
    }

    let mut patch = String::new();
    // Partially applying a new/deleted file's diff leaves a file behind, so it
    // must be a plain modification: git rejects "new file" with context lines.
    push_lines(&mut patch, &modification_header(hunks.file_header()));
    push_hunk_header(&mut patch, start, &new_body);
    push_lines(&mut patch, &new_body);
    Some(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/f b/f
--- a/f
+++ b/f
@@ -1,3 +1,3 @@
 keep
-old1
+new1
 tail
@@ -10,2 +10,3 @@
 ctx
-gone
+added1
+added2
";

    fn set(ix: &[usize]) -> HashSet<usize> {
        ix.iter().copied().collect()
    }

    #[test]
    fn hunk_patch_keeps_header_and_selected_hunk() {
        assert_eq!(
            hunk_patch(DIFF, 1, false).unwrap(),
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -10,2 +10,3 @@\n ctx\n-gone\n+added1\n+added2\n"
        );
        assert!(hunk_patch(DIFF, 2, false).is_none());
        assert!(hunk_patch("no hunks\n", 0, false).is_none());
    }

    #[test]
    fn staging_one_addition_drops_others_and_keeps_removals_as_context() {
        // Body of hunk 1: 0 " ctx", 1 "-gone", 2 "+added1", 3 "+added2".
        assert_eq!(
            lines_patch(DIFF, 1, &set(&[2]), false).unwrap(),
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -10,2 +10,3 @@\n ctx\n gone\n+added1\n"
        );
    }

    #[test]
    fn unstaging_one_removal_keeps_additions_as_context() {
        assert_eq!(
            lines_patch(DIFF, 1, &set(&[1]), true).unwrap(),
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -10,4 +10,3 @@\n ctx\n-gone\n added1\n added2\n"
        );
    }

    #[test]
    fn selection_without_change_lines_is_none() {
        assert!(lines_patch(DIFF, 0, &set(&[0, 3]), false).is_none());
        assert!(lines_patch(DIFF, 0, &set(&[]), false).is_none());
    }

    #[test]
    fn parses_hunk_starts_with_and_without_counts() {
        assert_eq!(parse_hunk_starts("@@ -10,2 +11,3 @@ fn x()"), Some((10, 11)));
        assert_eq!(parse_hunk_starts("@@ -1 +1 @@"), Some((1, 1)));
        assert_eq!(parse_hunk_starts("not a hunk"), None);
    }
}
