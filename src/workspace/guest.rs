use super::*;
use crate::sandbox::Sandbox;
use std::io::Write;

pub const CHECKOUT: &str = "/home/agent/workspace/checkout";
const BUNDLE: &str = "/home/agent/workspace/.looma-base.bundle";
const CANDIDATE: &str = "/home/agent/workspace/.looma-candidate.pack";
const BASE_REF: &str = "refs/heads/looma-base";
const MAX_PACK: usize = 512 * 1024 * 1024;
const KIT: &str = "oci://docker.io/sbx/codex@sha256:a3d321cae341ea330a69d1e8a45f62b56fcb330b340bdfd313e16791b257fa15";

#[derive(Clone)]
pub(super) struct Guest {
    sandbox: Sandbox,
    credential: String,
    pub(super) token: String,
}

impl Git {
    pub fn for_sandbox(
        root: PathBuf,
        name: String,
        email: String,
        timeout: Duration,
        sandbox: Sandbox,
        credential: String,
        token: String,
    ) -> Self {
        Self {
            root,
            name,
            email,
            timeout,
            guest: Some(Guest {
                sandbox,
                credential,
                token,
            }),
        }
    }

    pub async fn prepare(&self, repo: &Repo, work: &Work) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.prepare_fixture(repo, work).await;
        }
        self.update_guest_base(repo, work).await.map(|_| ())
    }

    pub async fn candidate(&self, repo: &Repo, work: &Work, commit: bool) -> Result<Candidate> {
        #[cfg(test)]
        if !self.isolated() {
            return self.candidate_fixture(repo, work, commit).await;
        }
        self.candidate_guest(repo, work, commit).await
    }

    pub async fn accept_remote(&self, repo: &Repo, work: &Work, head: &str) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.accept_remote_fixture(repo, work, head).await;
        }
        self.accept_guest_remote(repo, work, head).await
    }

    pub async fn push(&self, repo: &Repo, work: &Work, head: &str) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.push_fixture(repo, work, head).await;
        }
        self.push_guest(repo, work, head).await
    }

    pub async fn cleanup(&self, _repo: &Repo, work: &Work) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.cleanup_fixture(_repo, work).await;
        }
        self.cleanup_guest(work).await
    }

    pub fn isolated(&self) -> bool {
        self.guest.is_some()
    }

    fn worker_name(&self, w: &Work, deployment: &str) -> Result<String> {
        let (_, stem) = self.location(w)?;
        Ok(format!(
            "looma-{}",
            &crate::config::hash(format!("{deployment}/{stem}"))[..48]
        ))
    }

    pub async fn provision(&self, w: &mut Work, deployment: &str) -> Result<()> {
        let Some(guest) = &self.guest else {
            return Ok(());
        };
        let name = self.worker_name(w, deployment)?;
        if let Some(id) = &w.sandbox {
            ensure(
                guest
                    .sandbox
                    .inspect(id)
                    .await?
                    .is_some_and(|info| info.display_name.as_deref() == Some(&name)),
                "recorded issue sandbox unavailable or mismatched; retained execution state",
            )?;
            guest.sandbox.start(id).await?;
        } else {
            w.sandbox = Some(
                guest
                    .sandbox
                    .find_or_create(&name, KIT, &guest.credential)
                    .await?,
            );
        }
        Ok(())
    }

    pub async fn reconcile_worker(&self, w: &mut Work, deployment: &str) -> Result<bool> {
        let Some(guest) = &self.guest else {
            return Ok(false);
        };
        let name = self.worker_name(w, deployment)?;
        if let Some(id) = &w.sandbox {
            if let Some(info) = guest.sandbox.inspect(id).await? {
                ensure(
                    info.display_name.as_deref() == Some(&name),
                    "recorded sandbox identity mismatch",
                )?;
            }
        } else if let Some(info) = guest.sandbox.named(&name).await? {
            w.sandbox = Some(info.id);
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn stop(&self, w: &Work) -> Result<()> {
        if let (Some(guest), Some(id)) = (&self.guest, &w.sandbox) {
            guest.sandbox.stop(id).await?;
        }
        Ok(())
    }

    pub async fn guidance(&self, w: &Work, dir: &Path) -> Result<String> {
        if self.guest.is_some() {
            return self
                .shell(
                    w,
                    Some(CHECKOUT),
                    "if [ -f AGENTS.md ] && [ ! -L AGENTS.md ]; then head -c 65536 AGENTS.md; fi",
                    &[],
                )
                .await;
        }
        let path = dir.join("AGENTS.md");
        if path.is_symlink() {
            return Err(block("symlinked repository guidance"));
        }
        if !path.exists() {
            return Ok(String::new());
        }
        ensure(
            path.metadata().map_err(io_fault)?.len() <= 65536,
            "repository guidance exceeds 64 KiB",
        )?;
        fs::read_to_string(path).map_err(io_fault)
    }

    async fn shell(
        &self,
        work: &Work,
        cwd: Option<&str>,
        script: &str,
        args: &[&str],
    ) -> Result<String> {
        let guest = self
            .guest
            .as_ref()
            .ok_or_else(|| block("worker runtime unavailable"))?;
        let id = work
            .sandbox
            .as_deref()
            .ok_or_else(|| block("issue sandbox has not been recorded"))?;
        let cmd = ["sh", "-eu", "-c", script, "looma"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let result = guest.sandbox.exec(id, &cmd, cwd).await?;
        if result.exit_code != 0 {
            return Err(block(&format!(
                "worker Git operation failed (exit {})",
                result.exit_code
            )));
        }
        String::from_utf8(result.stdout).map_err(|_| block("worker Git output is not UTF-8"))
    }

    async fn trusted_git_dir(&self, r: &Repo, w: &Work) -> Result<()> {
        self.location(w)?;
        self.validate_repo(r).await?;
        if !w.path.try_exists().map_err(io_fault)? {
            let staged = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
            self.git(staged.path(), &["init", "--bare", "--template="])
                .await?;
            fs::rename(staged.path(), &w.path).map_err(io_fault)?;
        }
        canonical_dir(&w.path)?;
        ensure(
            !w.path.join(".git").try_exists().map_err(io_fault)?,
            "native worktree requires operator migration",
        )?;
        Ok(())
    }

    async fn update_guest_base(&self, r: &Repo, w: &Work) -> Result<String> {
        self.trusted_git_dir(r, w).await?;
        let refspec = format!("+refs/heads/{}:{BASE_REF}", r.base_branch);
        self.git(
            &w.path,
            &[
                "fetch",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                &r.clone_url,
                &refspec,
            ],
        )
        .await?;
        let base = self.rev(&w.path, BASE_REF).await?;
        let checkout_base = self
            .shell(
                w,
                None,
                r#"
            if [ -d "$1/.git" ]; then
                git -C "$1" rev-parse -q --verify refs/looma/base || true
            fi
        "#,
                &[CHECKOUT],
            )
            .await?;
        if checkout_base.trim() != base {
            let transfer = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
            let path = transfer.path().join("base.bundle");
            self.git(
                &w.path,
                &[
                    "bundle",
                    "create",
                    path.to_str()
                        .ok_or_else(|| block("invalid transfer path"))?,
                    BASE_REF,
                ],
            )
            .await?;
            ensure(
                path.metadata().map_err(io_fault)?.len() <= MAX_PACK as u64,
                "base bundle exceeds transfer limit",
            )?;
            let guest = self.guest.as_ref().unwrap();
            guest
                .sandbox
                .upload(
                    w.sandbox.as_deref().unwrap(),
                    BUNDLE,
                    fs::read(path).map_err(io_fault)?,
                )
                .await?;
            self.shell(w, None, r#"
                if [ ! -d "$1/.git" ]; then
                    mkdir -p "$1"
                    git -C "$1" init --template= -b "$3"
                fi
                git -C "$1" -c core.hooksPath=/dev/null fetch --no-tags --no-recurse-submodules "$2" 'refs/heads/looma-base:refs/looma/base'
                if ! git -C "$1" rev-parse -q --verify HEAD >/dev/null; then
                    git -C "$1" -c core.hooksPath=/dev/null switch -c "$3" refs/looma/base
                fi
                rm -- "$2"
            "#, &[CHECKOUT, BUNDLE, &w.branch]).await?;
        }
        Ok(base)
    }

    pub(super) async fn candidate_guest(
        &self,
        r: &Repo,
        w: &Work,
        commit: bool,
    ) -> Result<Candidate> {
        let base = self.update_guest_base(r, w).await?;
        let mode = if commit { "commit" } else { "verify" };
        let head = self.shell(w, Some(CHECKOUT), r#"
            export GIT_NO_REPLACE_OBJECTS=1
            test "$(git symbolic-ref HEAD)" = "refs/heads/$1"
            if [ -n "$(git status --porcelain --ignore-submodules=none)" ]; then
                test "$2" = commit
                git -c core.hooksPath=/dev/null add -A -- .
                git -c core.hooksPath=/dev/null -c "user.name=$3" -c "user.email=$4" commit --no-gpg-sign -qm "Implement $1"
            fi
            test -z "$(git status --porcelain --ignore-submodules=none)"
            git rev-parse --verify HEAD
        "#, &[&w.branch, mode, &self.name, &self.email]).await?.trim().to_owned();
        ensure(valid_sha(&head), "invalid worker candidate revision")?;
        if self
            .rev(&w.path, &format!("{head}^{{commit}}"))
            .await
            .is_err()
        {
            self.shell(
                w,
                Some(CHECKOUT),
                r#"
                export GIT_NO_REPLACE_OBJECTS=1
                printf '%s\n^%s\n' "$1" "$2" | git pack-objects --stdout --revs --thin > "$3"
            "#,
                &[&head, &base, CANDIDATE],
            )
            .await?;
            let bytes = self
                .guest
                .as_ref()
                .unwrap()
                .sandbox
                .download(w.sandbox.as_deref().unwrap(), CANDIDATE, MAX_PACK)
                .await?;
            let mut pack = tempfile::tempfile_in(&self.root).map_err(io_fault)?;
            pack.write_all(&bytes).map_err(io_fault)?;
            std::io::Seek::rewind(&mut pack).map_err(io_fault)?;
            let mut cmd = self.command();
            cmd.args(["index-pack", "--stdin", "--strict", "--fix-thin"]);
            self.run_input(cmd, &w.path, "validate candidate pack", Stdio::from(pack))
                .await?;
            ensure(
                self.rev(&w.path, &format!("{head}^{{commit}}")).await? == head,
                "candidate object missing or wrong type",
            )?;
        }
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
                    "--no-ext-diff",
                    "--no-textconv",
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
        ensure(!diff.is_empty(), "no meaningful implementation diff")?;
        Ok(Candidate {
            head,
            base,
            merge_base,
            diff,
        })
    }

    pub(super) async fn accept_guest_remote(&self, r: &Repo, w: &Work, head: &str) -> Result<()> {
        ensure(
            self.remote(r, &w.branch).await?.as_deref() == Some(head),
            "unexpected remote candidate",
        )?;
        fs::write(w.path.join("looma-published"), head).map_err(io_fault)
    }

    pub(super) async fn push_guest(&self, r: &Repo, w: &Work, head: &str) -> Result<()> {
        self.trusted_git_dir(r, w).await?;
        ensure(valid_sha(head), "invalid publication commit")?;
        let remote = self.remote(r, &w.branch).await?;
        if remote.as_deref() != Some(head) {
            let expected = match fs::read_to_string(w.path.join("looma-published")) {
                Ok(sha) => Some(sha),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(io_fault(error)),
            };
            ensure(
                remote == expected,
                "job branch changed or disappeared remotely",
            )?;
            self.git(
                &w.path,
                &[
                    "push",
                    "--no-follow-tags",
                    "--recurse-submodules=no",
                    "--",
                    &r.clone_url,
                    &format!("{head}:refs/heads/{}", w.branch),
                ],
            )
            .await?;
        }
        self.accept_guest_remote(r, w, head).await
    }

    pub(super) async fn cleanup_guest(&self, w: &Work) -> Result<()> {
        if let Some(id) = &w.sandbox {
            self.location(w)?;
            self.guest.as_ref().unwrap().sandbox.delete(id).await?;
            if w.path.try_exists().map_err(io_fault)? {
                canonical_dir(&w.path)?;
                ensure(!w.path.join(".git").exists(), "retaining legacy worktree")?;
                fs::remove_dir_all(&w.path).map_err(io_fault)?;
            }
        }
        Ok(())
    }
}
