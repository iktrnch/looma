//! Local Git fixtures for controller tests. Production workers always use Sandboxes.
use super::*;
impl Git {
    fn config(r: &Repo) -> String {
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tfileMode = true\n[remote \"origin\"]\n\turl = \"{}\"\n",
            r.clone_url
        )
    }

    async fn verify<'a>(&self, r: &Repo, w: &'a Work) -> Result<(&'a str, &'a str)> {
        let (namespace, stem) = self.location(w)?;
        self.validate_repo(r).await?;
        canonical_dir(&w.path)?;
        let gd = w.path.join(".git");
        canonical_dir(&gd)?;
        // A fetch, index refresh or publication marker must never write
        // through symlinks, including dangling links.
        for p in [
            "FETCH_HEAD",
            "packed-refs",
            &format!("{namespace}-published"),
            &format!("{namespace}-ready"),
            "objects/info",
            "objects/pack",
            "refs/heads",
            &format!("refs/heads/{namespace}"),
            "logs",
            "logs/HEAD",
            "logs/refs",
            "logs/refs/heads",
            &format!("logs/refs/heads/{namespace}"),
            &format!("refs/heads/{}", w.branch),
            &format!("logs/refs/heads/{}", w.branch),
        ] {
            ensure(!gd.join(p).is_symlink(), "symlinked Git metadata")?;
        }
        for p in ["config", "HEAD", "objects", "refs", "index"] {
            let path = gd.join(p);
            ensure(
                fs::canonicalize(&path).map_err(io_fault)? == path,
                "unexpected Git metadata path",
            )?;
        }
        for p in [
            "commondir",
            "config.worktree",
            "objects/info/alternates",
            "info/grafts",
            "MERGE_HEAD",
            "rebase-merge",
            "rebase-apply",
            "CHERRY_PICK_HEAD",
        ] {
            ensure(
                !gd.join(p).try_exists().map_err(io_fault)?,
                "alternate or unfinished Git state",
            )?;
        }
        ensure(
            fs::read_to_string(gd.join("config")).map_err(io_fault)? == Self::config(r),
            "workspace Git config or remote changed",
        )?;
        let root = self.git(&w.path, &["rev-parse", "--show-toplevel"]).await?;
        ensure(
            Path::new(root.trim_end()) == w.path,
            "unexpected Git repository root",
        )?;
        let head = self.git(&w.path, &["symbolic-ref", "HEAD"]).await?;
        ensure(
            head.trim_end() == format!("refs/heads/{}", w.branch) && w.branch != r.base_branch,
            "unexpected job branch",
        )?;
        Ok((namespace, stem))
    }

    async fn fetch(&self, r: &Repo, path: &Path) -> Result<String> {
        let src = format!("refs/heads/{}", r.base_branch);
        self.git(
            path,
            &[
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "origin",
                &src,
            ],
        )
        .await?;
        self.rev(path, "FETCH_HEAD").await
    }
    pub(super) async fn prepare_fixture(&self, r: &Repo, w: &Work) -> Result<()> {
        let (namespace, _) = self.location(w)?;
        let ready = w.path.join(format!(".git/{namespace}-ready"));
        self.validate_repo(r).await?;
        if w.path.try_exists().map_err(io_fault)? {
            self.verify(r, w).await?;
            ensure(
                ready.is_file(),
                "incomplete workspace setup, inspect before reuse",
            )?;
            self.fetch(r, &w.path).await?;
        } else {
            // No developer work exists here. Expose the checkout atomically
            // only after the initial network operations have succeeded.
            let staged = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
            self.git(staged.path(), &["init", "--template=", "-b", &w.branch])
                .await?;
            fs::write(staged.path().join(".git/config"), Self::config(r)).map_err(io_fault)?;
            let base = self.fetch(r, staged.path()).await?;
            self.git(staged.path(), &["switch", "-c", &w.branch, &base])
                .await?;
            fs::rename(staged.path(), &w.path).map_err(io_fault)?;
            self.verify(r, w).await?;
            self.verify(r, w).await?;
            fs::write(ready, b"").map_err(io_fault)?;
        }
        Ok(())
    }
    async fn clean(&self, w: &Work) -> Result<bool> {
        Ok(self
            .git(
                &w.path,
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=normal",
                    "--ignore-submodules=all",
                ],
            )
            .await?
            .is_empty())
    }

    pub(super) async fn candidate_fixture(
        &self,
        r: &Repo,
        w: &Work,
        commit: bool,
    ) -> Result<Candidate> {
        self.verify(r, w).await?;
        let base = self.fetch(r, &w.path).await?;
        if !self.clean(w).await? {
            ensure(commit, "unexpected uncommitted changes")?;
            self.git(&w.path, &["add", "-A", "--", "."]).await?;
            self.git(
                &w.path,
                &[
                    "-c",
                    &format!("user.name={}", self.name),
                    "-c",
                    &format!("user.email={}", self.email),
                    "commit",
                    "--no-gpg-sign",
                    "-m",
                    &format!("Implement {}", w.branch),
                ],
            )
            .await?;
            ensure(
                self.clean(w).await?,
                "uncommitted changes after publication commit",
            )?;
        }
        let head = self.rev(&w.path, "HEAD").await?;
        let merge_base = self
            .git(&w.path, &["merge-base", &base, &head])
            .await?
            .trim()
            .to_owned();
        ensure(valid_sha(&merge_base), "invalid merge base")?;
        let workflows = self
            .git(
                &w.path,
                &[
                    "diff",
                    "--name-only",
                    &merge_base,
                    &head,
                    "--",
                    ".github/workflows",
                ],
            )
            .await?;
        ensure(
            workflows.is_empty(),
            "workflow changes require a separate human-managed PR",
        )?;
        let diff = self
            .git(
                &w.path,
                &[
                    "diff",
                    "--binary",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    &merge_base,
                    &head,
                    "--",
                ],
            )
            .await?;
        ensure(
            !diff.is_empty(),
            "no meaningful diff, request human resolution",
        )?;
        Ok(Candidate {
            head,
            base,
            merge_base,
            diff,
        })
    }

    pub(super) async fn accept_remote_fixture(&self, r: &Repo, w: &Work, head: &str) -> Result<()> {
        let (namespace, _) = self.verify(r, w).await?;
        ensure(
            self.remote(r, &w.branch).await?.as_deref() == Some(head)
                && self.rev(&w.path, "HEAD").await? == head
                && self.clean(w).await?,
            "synchronized branch required",
        )?;
        fs::write(w.path.join(format!(".git/{namespace}-published")), head).map_err(io_fault)
    }

    pub(super) async fn push_fixture(&self, r: &Repo, w: &Work, head: &str) -> Result<()> {
        let (namespace, _) = self.verify(r, w).await?;
        ensure(
            head == self.rev(&w.path, "HEAD").await? && self.clean(w).await?,
            "candidate changed before push",
        )?;
        let previous = self.remote(r, &w.branch).await?;
        let published = w.path.join(format!(".git/{namespace}-published"));
        if previous.as_deref() != Some(head) {
            let expected = match fs::read_to_string(&published) {
                Ok(sha) => Some(sha),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(io_fault(e)),
            };
            ensure(
                previous == expected,
                "job branch changed or disappeared remotely",
            )?;
            self.git(
                &w.path,
                &[
                    "push",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                    "origin",
                    &format!("{head}:refs/heads/{}", w.branch),
                ],
            )
            .await?;
            ensure(
                self.remote(r, &w.branch).await?.as_deref() == Some(head),
                "remote head changed during push",
            )?;
        }
        fs::write(published, head).map_err(io_fault)
    }

    pub async fn snapshot(&self, r: &Repo, w: &Work, c: &Candidate) -> Result<TempDir> {
        self.verify(r, w).await?;
        ensure(
            self.rev(&w.path, "HEAD").await? == c.head && self.clean(w).await?,
            "stale candidate",
        )?;
        let snapshot = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
        // Checkout the index into an unrelated directory without sharing any
        // mutable Git state, developer caches or ignored files.
        self.git(
            &w.path,
            &[
                "checkout-index",
                "--all",
                &format!("--prefix={}/", snapshot.path().display()),
            ],
        )
        .await?;
        Ok(snapshot)
    }

    pub(super) async fn cleanup_fixture(&self, r: &Repo, w: &Work) -> Result<()> {
        self.location(w)?;
        if !w.path.try_exists().map_err(io_fault)? {
            return Ok(());
        }
        let (namespace, _) = self.verify(r, w).await?;
        ensure(
            self.clean(w).await?
                && self
                    .git(
                        &w.path,
                        &[
                            "status",
                            "--porcelain",
                            "--ignored",
                            "--ignore-submodules=all",
                        ],
                    )
                    .await?
                    .is_empty(),
            "retaining untracked or dirty work",
        )?;
        ensure(
            fs::read_to_string(w.path.join(format!(".git/{namespace}-published")))
                .map_err(io_fault)?
                == self.rev(&w.path, "HEAD").await?,
            "retaining unpublished commits",
        )?;
        // Do not invoke Git inside a nested repository with possibly
        // untrusted configuration or discard its independent local changes.
        let modes = self
            .git(&w.path, &["ls-files", "--format=%(objectmode)"])
            .await?;
        ensure(
            !modes.lines().any(|mode| mode == "160000"),
            "retaining workspace with Git submodules",
        )?;
        fs::remove_dir_all(&w.path).map_err(io_fault)
    }
}
