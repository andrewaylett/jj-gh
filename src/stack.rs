//! The stack model: jj changes above trunk, cut into segments, each of which
//! becomes one pull request.
//!
//! The changes are either a single linear stack, or the parents of an octopus
//! merge sitting at the head of the revset, each of which heads a stack of its
//! own. The merge commit is only there to keep the branches together: it never
//! becomes a PR. Either way the result is one or more independent *chains* of
//! segments; see [`chains`].

use std::collections::HashMap;
use std::ops::Range;

use anyhow::{Result, bail};

use crate::github::PullRequest;
use crate::jj::{Change, Jj};

/// Changes `trunk()..@`, leaving out `@` if `jj git push` would refuse it.
pub fn default_revset(jj: &Jj) -> String {
    format!("trunk()..@ ~ (@ & {})", jj.unpushable_revset())
}

#[derive(Debug, Clone)]
pub struct Segment {
    /// Existing bookmark, or the name one will be created with on submit.
    pub bookmark: String,
    /// True when `bookmark` does not exist yet.
    pub new_bookmark: bool,
    /// Oldest first; the last element is the segment head.
    pub changes: Vec<Change>,
    /// Index (in the same list) of the segment this one sits on, or `None`
    /// when it sits on trunk.
    pub base: Option<usize>,
}

/// The index ranges of `segments` that form one stack each, bottom first.
/// A stack starts wherever a segment has no base. There's more than one when
/// the changes were the parents of an octopus merge.
pub fn chains(segments: &[Segment]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for (i, s) in segments.iter().enumerate() {
        match (s.base, out.last_mut()) {
            (Some(_), Some(last)) => last.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// The name of the branch a segment's PR should target.
pub fn base_name<'a>(segments: &'a [Segment], i: usize, default_branch: &'a str) -> &'a str {
    segments[i]
        .base
        .map_or(default_branch, |b| segments[b].bookmark.as_str())
}

impl Segment {
    pub fn head(&self) -> &Change {
        self.changes.last().expect("segments are never empty")
    }

    pub fn title(&self) -> &str {
        self.head().title()
    }

    pub fn pr_body(&self) -> String {
        let mut body = self.head().body().to_string();
        if self.changes.len() > 1 {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            body.push_str("### Changes\n\n");
            for c in &self.changes {
                body.push_str(&format!("- {}\n", c.title()));
            }
        }
        body
    }

    /// Whether the PR's title and body are what `submit --update-description`
    /// would write. Line endings and surrounding whitespace don't count, since
    /// GitHub's web editor normalises them.
    pub fn description_matches(&self, pr: &PullRequest) -> bool {
        let norm = |s: &str| s.replace("\r\n", "\n").trim().to_string();
        norm(&pr.title) == norm(self.title()) && norm(&pr.body) == norm(&self.pr_body())
    }
}

pub struct Options<'a> {
    pub revset: &'a str,
    pub per_change: bool,
    pub prefix: &'a str,
    /// Bookmarks that must never be treated as stack members (the trunk).
    pub exclude: &'a [String],
}

/// Load the changes and cut them into segments. Fails if the revset isn't a
/// linear stack or an octopus of linear stacks, or if a change can't be
/// turned into a PR.
pub fn load(jj: &Jj, opts: &Options) -> Result<Vec<Segment>> {
    let changes = jj.changes(opts.revset)?;
    segment(changes, opts)
}

/// Drop the merge commits at the head of the set: those with several parents
/// and nothing above them. What's left are the octopus's branches.
fn without_octopus_heads(changes: Vec<Change>) -> Vec<Change> {
    let has_child: std::collections::HashSet<&str> = changes
        .iter()
        .flat_map(|c| c.parents.iter().map(String::as_str))
        .collect();
    let keep: Vec<bool> = changes
        .iter()
        .map(|c| c.parents.len() < 2 || has_child.contains(c.commit_id.as_str()))
        .collect();
    changes
        .into_iter()
        .zip(keep)
        .filter_map(|(c, keep)| keep.then_some(c))
        .collect()
}

/// Split `changes` (oldest first) into linear runs. A change continues a run
/// when its parent is the run's last change, and starts a new one when its
/// parent is outside the set.
fn split_chains(changes: Vec<Change>) -> Result<Vec<Vec<Change>>> {
    let mut chains: Vec<Vec<Change>> = Vec::new();
    let mut tip_of: HashMap<String, usize> = HashMap::new();
    for c in changes {
        let [parent] = c.parents.as_slice() else {
            bail!(
                "change {} has {} parents; only a merge at the head of the revset is \
                 treated as an octopus, so pick the branches with -r",
                c.short_id(),
                c.parents.len()
            );
        };
        match tip_of.remove(parent) {
            Some(i) => {
                tip_of.insert(c.commit_id.clone(), i);
                chains[i].push(c);
            }
            None if chains.iter().flatten().any(|o| o.commit_id == *parent) => bail!(
                "the revset isn't a single linear stack (problem at change {}); \
                 pick one with -r",
                c.short_id()
            ),
            None => {
                tip_of.insert(c.commit_id.clone(), chains.len());
                chains.push(vec![c]);
            }
        }
    }
    Ok(chains)
}

pub fn segment(changes: Vec<Change>, opts: &Options) -> Result<Vec<Segment>> {
    let changes = without_octopus_heads(changes);
    let mut segments = Vec::new();
    for chain in split_chains(changes)? {
        segment_chain(chain, opts, &mut segments)?;
    }
    Ok(segments)
}

fn segment_chain(changes: Vec<Change>, opts: &Options, out: &mut Vec<Segment>) -> Result<()> {
    for c in &changes {
        if c.conflict {
            bail!("change {} has conflicts; resolve them first", c.short_id());
        }
        if c.title().is_empty() {
            bail!(
                "change {} has no description; run `jj describe {}`",
                c.short_id(),
                c.short_id()
            );
        }
    }

    let mut below: Option<usize> = None;
    let mut pending: Vec<Change> = Vec::new();
    let n = changes.len();
    for (i, c) in changes.into_iter().enumerate() {
        let existing = c
            .bookmarks
            .iter()
            .filter(|b| !opts.exclude.contains(b))
            .min()
            .cloned();
        pending.push(c);
        let last = i + 1 == n;
        if existing.is_some() || opts.per_change || last {
            let head = pending.last().unwrap();
            let (bookmark, new_bookmark) = match existing {
                Some(b) => (b, false),
                None => (
                    format!(
                        "{}{}",
                        opts.prefix,
                        &head.change_id[..12.min(head.change_id.len())]
                    ),
                    true,
                ),
            };
            out.push(Segment {
                bookmark,
                new_bookmark,
                changes: std::mem::take(&mut pending),
                base: below,
            });
            below = Some(out.len() - 1);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(id: &str, parent: &str, desc: &str, bookmarks: &[&str]) -> Change {
        Change {
            change_id: format!("{id:k<32}"),
            commit_id: id.into(),
            description: desc.into(),
            empty: false,
            conflict: false,
            parents: vec![parent.into()],
            bookmarks: bookmarks.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn opts(per_change: bool) -> Options<'static> {
        Options {
            revset: "",
            per_change,
            prefix: "push-",
            exclude: &[],
        }
    }

    #[test]
    fn groups_by_bookmark_and_names_the_tail() {
        let cs = vec![
            ch("a", "root", "one\n", &[]),
            ch("b", "a", "two\n", &["feature-b"]),
            ch("c", "b", "three\n", &[]),
        ];
        let segs = segment(cs, &opts(false)).unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].bookmark, "feature-b");
        assert!(!segs[0].new_bookmark);
        assert_eq!(segs[0].changes.len(), 2);
        assert!(segs[1].new_bookmark);
        assert!(segs[1].bookmark.starts_with("push-ckkk"));
    }

    fn pr(title: &str, body: &str) -> PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": 1, "title": title, "body": body, "url": "", "state": "OPEN",
            "isDraft": false, "baseRefName": "main", "headRefName": "b",
            "headRefOid": "a", "reviewDecision": null, "mergeable": null,
        }))
        .unwrap()
    }

    #[test]
    fn description_comparison_ignores_line_endings_and_padding() {
        let segs = segment(
            vec![ch("a", "root", "one\n\nbody text\n", &[])],
            &opts(false),
        )
        .unwrap();
        assert!(segs[0].description_matches(&pr("one", "body text")));
        assert!(segs[0].description_matches(&pr("one", "body text\r\n")));
        assert!(!segs[0].description_matches(&pr("one", "other")));
        assert!(!segs[0].description_matches(&pr("two", "body text")));
    }

    #[test]
    fn per_change_makes_one_segment_each() {
        let cs = vec![ch("a", "root", "one", &[]), ch("b", "a", "two", &[])];
        assert_eq!(segment(cs, &opts(true)).unwrap().len(), 2);
    }

    #[test]
    fn rejects_forks_and_undescribed_changes() {
        let forked = vec![
            ch("a", "root", "one", &[]),
            ch("b", "a", "two", &[]),
            ch("c", "a", "three", &[]),
        ];
        assert!(segment(forked, &opts(false)).is_err());
        let blank = vec![ch("a", "root", "", &[])];
        assert!(segment(blank, &opts(false)).is_err());
    }

    fn merge(id: &str, parents: &[&str]) -> Change {
        Change {
            parents: parents.iter().map(|p| p.to_string()).collect(),
            ..ch(id, "", "merge", &[])
        }
    }

    #[test]
    fn octopus_head_is_dropped_and_each_parent_is_its_own_stack() {
        let cs = vec![
            ch("a", "root", "one", &[]),
            ch("b", "a", "two", &[]),
            ch("c", "root", "three", &[]),
            merge("m", &["b", "c"]),
        ];
        let segs = segment(cs, &opts(false)).unwrap();
        // Each branch has no bookmarks, so each is a single PR for the whole run.
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].changes.len(), 2);
        assert_eq!(segs[1].changes.len(), 1);
        assert!(segs.iter().all(|s| s.base.is_none()));
        assert_eq!(chains(&segs), vec![0..1, 1..2]);
    }

    #[test]
    fn per_change_stacks_keep_their_own_bases() {
        let cs = vec![
            ch("a", "root", "one", &[]),
            ch("b", "a", "two", &[]),
            ch("c", "root", "three", &[]),
            ch("d", "c", "four", &[]),
            merge("m", &["b", "d", "x"]),
        ];
        let segs = segment(cs, &opts(true)).unwrap();
        let bases: Vec<_> = segs.iter().map(|s| s.base).collect();
        assert_eq!(bases, vec![None, Some(0), None, Some(2)]);
        assert_eq!(chains(&segs), vec![0..2, 2..4]);
        assert_eq!(base_name(&segs, 1, "main"), segs[0].bookmark);
        assert_eq!(base_name(&segs, 2, "main"), "main");
    }

    #[test]
    fn a_single_parent_chain_is_still_a_stack() {
        let cs = vec![ch("a", "root", "one", &[]), ch("b", "a", "two", &[])];
        assert_eq!(chains(&segment(cs, &opts(true)).unwrap()), vec![0..2]);
    }

    #[test]
    fn merges_below_the_head_are_rejected() {
        let cs = vec![
            ch("a", "root", "one", &[]),
            ch("b", "root", "two", &[]),
            merge("m", &["a", "b"]),
            ch("c", "m", "four", &[]),
        ];
        assert!(segment(cs, &opts(false)).is_err());
    }

    #[test]
    fn excluded_bookmarks_are_ignored() {
        let excl = vec!["main".to_string()];
        let o = Options {
            exclude: &excl,
            ..opts(false)
        };
        let segs = segment(vec![ch("a", "root", "one", &["main"])], &o).unwrap();
        assert!(segs[0].new_bookmark);
    }
}
