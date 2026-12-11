//! Who a directory's threads are shared with, as the `orgs` of the config files covering it say.
//!
//! The first file to decide settles it: each project's at and above the directory, the nearest
//! first, then the user's own. A file decides with a list, or with a function of the directory
//! that returns one. The function may return `nil` instead, which leaves it to the next file.
//!
//! The function may also return a directory, which sends the lookup to the projects' files at and
//! above that directory. If none of them decides, the lookup goes on to the file after the one that
//! sent it, as it would after `nil`: a directory that sets nothing changes nothing. The files the
//! lookup was sent to never include the user's own, as that file may be what sent it. A lookup
//! follows one directory, so a file there that sends it on again fails.
//!
//! A function that returns the directory it's asked about leaves it to the next file, as the lookup
//! is already there. For example, a function that sends each checkout to its main worktree leaves
//! the lookup that reaches the main worktree to the next file.
//!
//! A function runs in the VM its file ran in, under the same memory limit and a time limit of its
//! own.

use std::path::{Path, PathBuf};

use atuin_common::path::{AbsPathBuf, NotAbsoluteError};
use mlua::{Function, Lua, LuaSerdeExt as _, Value};
use serde::Serialize;
use thiserror::Error;

use super::{ConfigFile, Evaluated, LoadError, MAX_PATH_BYTES, Orgs, vm};

/// Who a directory's threads are shared with, and the config file that decided it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWith {
    path: PathBuf,
    orgs: Orgs,
}

impl SharedWith {
    /// Who the threads that run in `dir` are shared with, by the first config file to decide: each
    /// project's at and above `dir`, the nearest first, then the user's own in `atuin_home`.
    ///
    /// `None` when no file decides. Fails if a file it reaches can't be read or run, or the file's
    /// function can't answer. **Blocks** as [`ConfigFile::in_dir`] does.
    pub fn lookup(dir: &Path, atuin_home: Option<&Path>) -> Result<Option<Self>, LoadError> {
        let users = atuin_home.into_iter().filter_map(|home| Evaluated::in_dir(home).transpose());
        Self::first(Evaluated::projects(dir).chain(users), dir, Hop::Asked)
    }

    /// The config file that decided.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn orgs(&self) -> &Orgs {
        &self.orgs
    }

    #[must_use]
    pub fn into_orgs(self) -> Orgs {
        self.orgs
    }

    /// What the first of `files` to decide for `dir` decides. A file further on is never run.
    fn first(
        files: impl Iterator<Item = Result<Evaluated, LoadError>>,
        dir: &Path,
        hop: Hop,
    ) -> Result<Option<Self>, LoadError> {
        for file in files {
            if let Some(shared) = Self::decided_by(file?, dir, hop)? {
                return Ok(Some(shared));
            }
        }
        Ok(None)
    }

    fn decided_by(file: Evaluated, dir: &Path, hop: Hop) -> Result<Option<Self>, LoadError> {
        let (path, answer) = file.answer(dir)?;
        match (answer, hop) {
            (Answer::Orgs(orgs), _) => Ok(Some(Self { path, orgs })),
            (Answer::Undecided, _) => Ok(None),
            (Answer::Dir(sent_to), _) if sent_to == dir => Ok(None),
            (Answer::Dir(sent_to), Hop::Asked) => {
                Self::first(Evaluated::projects(&sent_to), &sent_to, Hop::Sent)
            }
            (Answer::Dir(sent_to), Hop::Sent) => Err(LoadError::Orgs {
                path,
                source: mlua::Error::external(OrgsError::SentOn(sent_to)),
            }),
        }
    }
}

/// How a lookup reached the files it asks.
#[derive(Debug, Clone, Copy)]
enum Hop {
    /// From the directory it was asked about.
    Asked,
    /// From the directory a function sent it to.
    Sent,
}

/// What a file's `orgs` says about a directory.
#[derive(Debug)]
enum Answer {
    Orgs(Orgs),
    /// Ask the projects' files at and above this directory instead.
    Dir(PathBuf),
    /// Leave it to the next file.
    Undecided,
}

impl Evaluated {
    /// What the file's `orgs` says about `dir`, with the file's path.
    fn answer(self, dir: &Path) -> Result<(PathBuf, Answer), LoadError> {
        let Self {
            file: ConfigFile { path, config },
            orgs: function,
            ..
        } = self;
        let answer = match (function, config.orgs) {
            (Some(function), _) => function.call(dir).map_err(|source| LoadError::Orgs {
                path: path.clone(),
                source,
            })?,
            (None, Some(orgs)) => Answer::Orgs(orgs),
            (None, None) => Answer::Undecided,
        };
        Ok((path, answer))
    }
}

/// A config file's `orgs` function, with the VM it runs in.
#[derive(Debug)]
pub(super) struct OrgsFunction {
    lua: Lua,
    function: Function,
}

impl OrgsFunction {
    pub(super) const fn new(lua: Lua, function: Function) -> Self {
        Self { lua, function }
    }

    fn call(&self, dir: &Path) -> mlua::Result<Answer> {
        let context = self.lua.to_value(&Context { dir })?;
        vm::limit_to(&self.lua, vm::CALL_TIME_LIMIT);
        match self.function.call::<Value>(context)? {
            Value::Nil => Ok(Answer::Undecided),
            // A list goes through the same bounds as one the file sets, as serde copies it.
            orgs @ Value::Table(_) => Ok(Answer::Orgs(self.lua.from_value(orgs)?)),
            Value::String(sent_to) => {
                let len = sent_to.as_bytes().len();
                if len > MAX_PATH_BYTES {
                    return Err(mlua::Error::external(OrgsError::TooLong(len)));
                }
                let sent_to = AbsPathBuf::new(&*sent_to.to_str()?)
                    .map_err(|err| mlua::Error::external(OrgsError::Relative(err)))?;
                Ok(Answer::Dir(sent_to.normalize_lexically().into_path_buf()))
            }
            other => Err(mlua::Error::external(OrgsError::NotAnAnswer(other.type_name()))),
        }
    }
}

/// What an `orgs` function is asked about.
#[derive(Serialize)]
struct Context<'a> {
    dir: &'a Path,
}

#[derive(Debug, Error)]
enum OrgsError {
    #[error("the function returned a {0}; it returns a list of organizations, a directory, or nil")]
    NotAnAnswer(&'static str),
    #[error("the function returned a relative directory")]
    Relative(#[source] NotAbsoluteError),
    #[error("the function returned a directory of {0} bytes; one is at most {MAX_PATH_BYTES}")]
    TooLong(usize),
    #[error(
        "the function sent the lookup on to {}, but a lookup follows one directory and a function \
         already sent it here",
        .0.display()
    )]
    SentOn(PathBuf),
}

#[cfg(test)]
mod tests {
    use std::fs;

    use atuin_common::path::PathBufExt as _;
    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;
    use crate::lua_config::git::FakeGit;

    // The functions below match `[/\\]`, as Windows separates a path's components with either.

    const ACME: &str = r#"atuin.config = { orgs = { "acme" } }"#;
    const USERS: &str = r#"atuin.config = { orgs = { "user-org" } }"#;

    /// Sends the lookup for a worktree, `projects/worktrees/<name>`, to the main checkout at
    /// `projects/main`.
    const WORKTREES_TO_MAIN: &str = r#"atuin.config = { orgs = function(ctx)
  local projects = ctx.dir:match("^(.*)[/\\]worktrees[/\\][^/\\]+$")
  return projects and projects .. "/main"
end }"#;

    /// Shares with the org named as the directory it's asked about.
    const ORG_PER_DIR: &str =
        r#"atuin.config = { orgs = function(ctx) return { ctx.dir:match("[^/\\]+$") } end }"#;

    /// Sends every lookup to the directory it's asked about.
    const SENDS_TO_ITSELF: &str = r"atuin.config = { orgs = function(ctx) return ctx.dir end }";

    /// Sends every lookup under `projects` to `elsewhere/main`, beside `projects`.
    const SENDS_ELSEWHERE: &str = r#"atuin.config = { orgs = function(ctx)
  return (ctx.dir:gsub("[/\\]projects[/\\].*$", "/elsewhere/main"))
end }"#;

    /// Sends every lookup to the parent of the directory it's asked about.
    const SENDS_TO_ITS_PARENT: &str =
        r#"atuin.config = { orgs = function(ctx) return ctx.dir:match("^(.+)[/\\][^/\\]+$") end }"#;

    /// Sends the lookup for a checkout to its main worktree, as `@atuinsh/git` finds it.
    const GIT_MAIN_WORKTREE: &str = r#"local git = require("@atuinsh/git")
atuin.config = { orgs = function(ctx)
  local repo = git.repo(ctx.dir)
  return repo and repo:main_worktree()
end }"#;

    /// A temp dir holding the user's own config file in `home`, and their projects in `projects`.
    struct Tree(TempDir);

    impl Tree {
        /// Writes each version 1 config file at its path, with its body.
        fn new(files: &[(&str, &str)]) -> Self {
            let root = tempfile::tempdir().expect("a temp dir");
            for (file, body) in files {
                let path = root.path().join(file);
                fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
                fs::write(&path, format!("-- atuin:version=1\n{body}")).expect("write");
            }
            Self(root)
        }

        fn path(&self, file: &str) -> PathBuf {
            self.0.path().join(file)
        }

        fn shared_with(&self, dir: &str) -> Result<Option<SharedWith>, LoadError> {
            let dir = self.path("projects").joined(dir);
            SharedWith::lookup(&dir, Some(&self.path("home")))
        }

        fn orgs_of(&self, dir: &str) -> Result<Option<Vec<String>>, LoadError> {
            let shared = self.shared_with(dir)?;
            Ok(shared.map(|shared| shared.orgs().iter().map(ToString::to_string).collect()))
        }
    }

    #[rstest]
    #[case::a_list(
        &[("projects/work/atuin.lua", r#"atuin.config = { orgs = function() return { "acme" } end }"#)],
        "work",
        Some(&["acme"][..])
    )]
    #[case::an_empty_list_shares_with_nobody(
        &[("home/atuin.lua", USERS), ("projects/work/atuin.lua", "atuin.config = { orgs = function() return {} end }")],
        "work",
        Some(&[][..])
    )]
    #[case::nil_leaves_it_to_the_next_file(
        &[("home/atuin.lua", USERS), ("projects/work/atuin.lua", "atuin.config = { orgs = function() return nil end }")],
        "work",
        Some(&["user-org"][..])
    )]
    #[case::asked_about_the_directory_looked_up(
        &[("projects/atuin.lua", ORG_PER_DIR)],
        "work/globex",
        Some(&["globex"][..])
    )]
    #[case::a_directory_takes_the_orgs_set_there(
        &[("home/atuin.lua", WORKTREES_TO_MAIN), ("projects/main/atuin.lua", ACME)],
        "worktrees/feature",
        Some(&["acme"][..])
    )]
    #[case::a_function_there_is_asked_about_that_directory(
        &[("home/atuin.lua", WORKTREES_TO_MAIN), ("projects/main/atuin.lua", ORG_PER_DIR)],
        "worktrees/feature",
        Some(&["main"][..])
    )]
    #[case::a_projects_file_may_send_it(
        &[("projects/worktrees/atuin.lua", WORKTREES_TO_MAIN), ("projects/main/atuin.lua", ACME)],
        "worktrees/feature",
        Some(&["acme"][..])
    )]
    #[case::a_directory_where_nothing_decides_decides_nothing(
        &[("home/atuin.lua", WORKTREES_TO_MAIN), ("projects/main/atuin.lua", "atuin.config = {}")],
        "worktrees/feature",
        None
    )]
    #[case::a_directory_where_nothing_decides_leaves_it_to_the_next_file(
        &[
            ("home/atuin.lua", USERS),
            ("projects/worktrees/atuin.lua", WORKTREES_TO_MAIN),
            ("projects/main/atuin.lua", "atuin.config = {}"),
        ],
        "worktrees/feature",
        Some(&["user-org"][..])
    )]
    #[case::a_directory_never_reaches_the_users_own_file(
        &[("home/atuin.lua", SENDS_TO_ITS_PARENT)],
        "work",
        None
    )]
    #[case::the_directory_asked_about_leaves_it_to_the_next_file(
        &[("home/atuin.lua", USERS), ("projects/work/atuin.lua", SENDS_TO_ITSELF)],
        "work",
        Some(&["user-org"][..])
    )]
    #[case::the_directory_sent_to_leaves_it_to_the_next_file(
        &[
            ("home/atuin.lua", SENDS_ELSEWHERE),
            ("elsewhere/main/atuin.lua", SENDS_TO_ITSELF),
            ("elsewhere/atuin.lua", ACME),
        ],
        "work",
        Some(&["acme"][..])
    )]
    fn a_function_decides_for_a_directory(
        #[case] files: &[(&str, &str)],
        #[case] dir: &str,
        #[case] expected: Option<&[&str]>,
    ) {
        let tree = Tree::new(files);

        let orgs = tree.orgs_of(dir).expect("a lookup");

        let orgs: Option<Vec<&str>> =
            orgs.as_ref().map(|orgs| orgs.iter().map(String::as_str).collect());
        assert_eq!(orgs.as_deref(), expected);
    }

    /// A file can share a linked worktree's threads as its main checkout's are, wherever the
    /// worktree is. Any other checkout is its own main worktree, where the lookup already is.
    #[cfg(not(windows))]
    #[rstest]
    #[case::a_linked_worktree("feature/src", Some(&["acme"][..]))]
    #[case::a_checkout_that_sets_none("other/src", None)]
    #[case::outside_a_checkout("plain", None)]
    fn a_function_finds_the_main_worktree_with_git(
        #[values("home/atuin.lua", "projects/atuin.lua")] file: &str,
        #[case] dir: &str,
        #[case] expected: Option<&[&str]>,
    ) {
        let tree = Tree::new(&[
            (file, GIT_MAIN_WORKTREE),
            ("projects/main/atuin.lua", ACME),
            ("projects/other/atuin.lua", "atuin.config = {}"),
        ]);
        FakeGit::checkout(&tree.path("projects/main"));
        FakeGit::worktree(&tree.path("projects/feature"), &tree.path("projects/main"));
        FakeGit::checkout(&tree.path("projects/other"));

        let orgs = tree.orgs_of(dir).expect("a lookup");

        let orgs: Option<Vec<&str>> =
            orgs.as_ref().map(|orgs| orgs.iter().map(String::as_str).collect());
        assert_eq!(orgs.as_deref(), expected);
    }

    /// `atuin workspace orgs` names the file that decided, which for a lookup a function sent on
    /// is the file where the lookup was sent.
    #[rstest]
    fn a_sent_lookup_is_decided_by_the_file_there() {
        let tree =
            Tree::new(&[("home/atuin.lua", WORKTREES_TO_MAIN), ("projects/main/.atuin.lua", ACME)]);

        let shared = tree.shared_with("worktrees/feature").expect("a lookup").expect("a decision");

        assert_eq!(shared.path(), tree.path("projects/main/.atuin.lua"));
    }

    /// A function that can't answer fails the lookup, as the file may be what keeps a thread to
    /// itself.
    #[rstest]
    #[case::raises(r#"function() error("no") end"#)]
    #[case::returns_a_boolean("function() return true end")]
    #[case::returns_a_number("function() return 1 end")]
    #[case::returns_a_relative_directory(r#"function() return "main" end"#)]
    #[case::returns_a_directory_too_long_to_exist(
        r#"function() return "/" .. string.rep("x/", 500000) end"#
    )]
    #[case::returns_a_slug_that_isnt_one(r#"function() return { "ac me" } end"#)]
    #[case::runs_forever("function() while true do end end")]
    fn a_function_that_cant_answer_fails(#[case] function: &str) {
        let tree = Tree::new(&[(
            "projects/work/atuin.lua",
            &format!("atuin.config = {{ orgs = {function} }}"),
        )]);

        let err = tree.shared_with("work").expect_err("no answer");

        assert!(
            matches!(&err, LoadError::Orgs { path, .. } if *path == tree.path("projects/work/atuin.lua")),
            "{err:?}"
        );
    }

    /// A lookup follows one directory, so files that send it to each other can't loop.
    #[rstest]
    fn a_file_a_lookup_was_sent_to_cant_send_it_on() {
        let tree = Tree::new(&[
            ("home/atuin.lua", WORKTREES_TO_MAIN),
            ("projects/main/atuin.lua", SENDS_TO_ITS_PARENT),
        ]);

        let err = tree.shared_with("worktrees/feature").expect_err("a second directory");

        assert!(
            matches!(&err, LoadError::Orgs { path, .. } if *path == tree.path("projects/main/atuin.lua")),
            "{err:?}"
        );
    }
}
