use super::*;
use crate::agent::sandbox::{CHECKOUT, Sandbox};
use std::io::Write;

const BUNDLE: &str = "/home/agent/workspace/.looma-base.bundle";
const CANDIDATE: &str = "/home/agent/workspace/.looma-candidate.pack";
const BASE_REF: &str = "refs/heads/looma-base";
const PR_REF: &str = "refs/heads/looma-pr";
const MAX_PACK: usize = 512 * 1024 * 1024;

#[derive(Clone)]
pub(super) struct Guest {
    sandbox: Sandbox,
    credential: String,
}

impl Git {
    pub fn for_sandbox(cfg: &crate::config::Config, sandbox: Sandbox) -> Result<Self> {
        Ok(Self::with_forge(
            cfg,
            sandbox,
            Github::new(&cfg.github, &cfg.repositories)?,
        ))
    }

    /// Use a supplied GitHub API origin and explicit local repository paths.
    pub fn for_local_sandbox(
        cfg: &crate::config::Config,
        sandbox: Sandbox,
        api: &str,
    ) -> Result<Self> {
        let uri = reqwest::Url::parse(api).map_err(|_| block("invalid local GitHub origin"))?;
        ensure(
            uri.scheme() == "http"
                && uri.host_str() == Some("127.0.0.1")
                && cfg.repositories.iter().all(|repo| {
                    Path::new(&repo.clone_url).is_dir() && Path::new(&repo.clone_url).is_absolute()
                }),
            "expected loopback GitHub and absolute local repositories",
        )?;
        let pem = fs::read(&cfg.github.private_key).map_err(io_fault)?;
        let mut git = Self::with_forge(
            cfg,
            sandbox,
            Github::app(cfg.github.app_id, &pem, &cfg.repositories, api)?,
        );
        git.local_remote = true;
        Ok(git)
    }

    fn with_forge(cfg: &crate::config::Config, sandbox: Sandbox, forge: Github) -> Self {
        let service = &cfg.service;
        Self {
            root: service.workspace_root.clone(),
            name: service.git_name.clone(),
            email: service.git_email.clone(),
            timeout: Duration::from_secs(service.command_timeout_seconds),
            forge: Arc::new(forge),
            local_remote: false,
            guest: Some(Guest {
                sandbox,
                credential: cfg.sandbox.credential.clone(),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn isolated(&self) -> bool {
        self.guest.is_some()
    }

    pub(crate) fn worker_name(&self, w: &Work, deployment: &str) -> Result<String> {
        let (_, stem) = self.location(w)?;
        Ok(format!(
            "looma-{}",
            &crate::config::hash(format!("{deployment}/{stem}"))[..48]
        ))
    }

    pub(crate) async fn provision(
        &self,
        repo: &Repo,
        w: &mut Work,
        deployment: &str,
    ) -> Result<()> {
        let Some(guest) = &self.guest else {
            return Ok(());
        };
        let name = self.worker_name(w, deployment)?;
        let saved = w.sandbox.is_some();
        if !saved {
            self.trusted_git_dir(w).await?;
            w.sandbox = Some(
                guest
                    .sandbox
                    .find_or_create(&name, &repo.mixins, &guest.credential)
                    .await?,
            );
        }
        if let Some(id) = &w.sandbox {
            guest.sandbox.worker_state(id, &name, true, saved).await?;
        }
        Ok(())
    }

    pub(crate) async fn stop(&self, w: &Work, deployment: &str) -> Result<()> {
        if let (Some(guest), Some(id)) = (&self.guest, &w.sandbox) {
            guest
                .sandbox
                .worker_state(id, &self.worker_name(w, deployment)?, false, true)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn prepare(&self, repo: &Repo, work: &Work) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.prepare_fixture(repo, work).await;
        }
        self.update_guest_base(repo, work).await?;
        Ok(())
    }

    fn worker<'a>(&'a self, work: &'a Work) -> Result<(&'a Sandbox, &'a str)> {
        self.guest
            .as_ref()
            .zip(work.sandbox.as_deref())
            .map(|(guest, id)| (&guest.sandbox, id))
            .ok_or_else(|| block("issue sandbox has not been recorded"))
    }

    async fn shell(
        &self,
        work: &Work,
        cwd: Option<&str>,
        script: &str,
        args: &[&str],
    ) -> Result<String> {
        let (sandbox, id) = self.worker(work)?;
        let cmd = ["sh", "-eu", "-c", script, "looma"]
            .into_iter()
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let result = sandbox.exec(id, &cmd, cwd).await?;
        if result.exit_code != 0 {
            return Err(block(&format!(
                "worker Git operation failed (exit {})",
                result.exit_code
            )));
        }
        String::from_utf8(result.stdout).map_err(|_| block("worker Git output is not UTF-8"))
    }

    async fn trusted_git_dir(&self, w: &Work) -> Result<()> {
        self.location(w)?;
        if !w.path.try_exists().map_err(io_fault)? {
            let staged = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
            self.git(staged.path(), &["init", "--bare", "--template="])
                .await?;
            fs::rename(staged.path(), &w.path).map_err(io_fault)?;
        }
        canonical_dir(&w.path)?;
        ensure(
            w.path.join("objects").is_dir() && !w.path.join(".git").exists(),
            "expected a controller-owned bare repository",
        )
    }

    async fn fetch_ref(&self, r: &Repo, w: &Work, branch: &str, target: &str) -> Result<String> {
        self.trusted_git_dir(w).await?;
        let refspec = format!("+refs/heads/{branch}:{target}");
        self.git_remote(
            r,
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
        self.rev(&w.path, target).await
    }

    async fn update_guest_base(&self, r: &Repo, w: &Work) -> Result<String> {
        let base = self.fetch_ref(r, w, &r.base_branch, BASE_REF).await?;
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
            self.upload_bundle(w, BASE_REF).await?;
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

    async fn upload_bundle(&self, w: &Work, reference: &str) -> Result<()> {
        let transfer = tempfile::tempdir_in(&self.root).map_err(io_fault)?;
        let path = transfer.path().join("transfer.bundle");
        self.git(
            &w.path,
            &[
                "bundle",
                "create",
                path.to_str()
                    .ok_or_else(|| block("invalid transfer path"))?,
                reference,
            ],
        )
        .await?;
        ensure(
            path.metadata().map_err(io_fault)?.len() <= MAX_PACK as u64,
            "Git bundle exceeds transfer limit",
        )?;
        let (sandbox, id) = self.worker(w)?;
        sandbox
            .upload(id, BUNDLE, fs::read(path).map_err(io_fault)?)
            .await?;
        Ok(())
    }

    pub(crate) async fn candidate(&self, r: &Repo, w: &Work, commit: bool) -> Result<Candidate> {
        #[cfg(test)]
        if !self.isolated() {
            return self.candidate_fixture(r, w, commit).await;
        }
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
            let (sandbox, id) = self.worker(w)?;
            let bytes = sandbox.download(id, CANDIDATE, MAX_PACK).await?;
            let mut pack = tempfile::tempfile_in(&self.root).map_err(io_fault)?;
            pack.write_all(&bytes).map_err(io_fault)?;
            std::io::Seek::rewind(&mut pack).map_err(io_fault)?;
            let mut cmd = self.command();
            cmd.args(["index-pack", "--stdin", "--strict", "--fix-thin"]);
            self.checked(cmd, &w.path, "index-pack", Stdio::from(pack))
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

    pub(crate) async fn synchronize_candidate(
        &self,
        r: &Repo,
        w: &Work,
        pr: &Pr,
        previous: &str,
    ) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.synchronize_fixture(r, w, &pr.head, previous).await;
        }
        self.update_guest_base(r, w).await?;
        let fetched = self.fetch_ref(r, w, &w.branch, PR_REF).await?;
        if fetched != pr.head {
            return Err(Fault::Changed);
        }
        self.upload_bundle(w, PR_REF).await?;
        self.shell(w, Some(CHECKOUT), r#"
            export GIT_NO_REPLACE_OBJECTS=1
            test "$(git symbolic-ref HEAD)" = "refs/heads/$1"
            test -z "$(git status --porcelain --ignore-submodules=none)"
            current="$(git rev-parse --verify HEAD)"
            test "$current" = "$2" || test "$current" = "$3"
            git -c core.hooksPath=/dev/null fetch --no-tags --no-recurse-submodules "$4" "$5"
            test "$(git rev-parse --verify FETCH_HEAD)" = "$3"
            git -c core.hooksPath=/dev/null -c submodule.recurse=false switch --no-overwrite-ignore -C "$1" "$3"
            rm -- "$4"
        "#, &[&w.branch, previous, &pr.head, BUNDLE, PR_REF]).await?;
        Ok(())
    }

    pub(crate) async fn publish_branch(
        &self,
        r: &Repo,
        w: &Work,
        head: &str,
        expected: Option<&str>,
    ) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.push_fixture(r, w, head).await;
        }
        self.trusted_git_dir(w).await?;
        ensure(
            w.branch != r.base_branch && valid_sha(head),
            "unsafe publication refspec",
        )?;
        let remote = self.remote(r, &w.branch).await?;
        if remote.as_deref() == Some(head) {
            return Ok(());
        }
        ensure(
            remote.as_deref() == expected,
            "job branch changed or disappeared remotely",
        )?;
        if let Some(previous) = expected {
            self.git(&w.path, &["merge-base", "--is-ancestor", previous, head])
                .await?;
        }
        let branch = format!("refs/heads/{}", w.branch);
        self.git_remote(
            r,
            &w.path,
            &[
                "push",
                "--no-follow-tags",
                "--recurse-submodules=no",
                &format!(
                    "--force-with-lease={branch}:{}",
                    expected.unwrap_or_default()
                ),
                "--",
                &r.clone_url,
                &format!("{head}:{branch}"),
            ],
        )
        .await?;
        Ok(())
    }

    pub async fn cleanup(&self, _repo: &Repo, w: &Work, deployment: &str) -> Result<()> {
        #[cfg(test)]
        if !self.isolated() {
            return self.cleanup_fixture(_repo, w).await;
        }
        if w.sandbox.is_some() {
            let expected = self.worker_name(w, deployment)?;
            let (sandbox, id) = self.worker(w)?;
            if let Some(info) = sandbox.inspect(id).await? {
                ensure(
                    info.display_name.as_deref() == Some(&expected),
                    "sandbox identity mismatch",
                )?;
                sandbox.delete(id).await?;
            }
            if w.path.try_exists().map_err(io_fault)? {
                canonical_dir(&w.path)?;
                ensure(!w.path.join(".git").exists(), "retaining legacy worktree")?;
                fs::remove_dir_all(&w.path).map_err(io_fault)?;
            }
        }
        Ok(())
    }
}
