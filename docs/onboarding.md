# Guided installation

Download the published installer into a new private directory. Review the script before running it. The wizard writes the configuration for you. Keep the same checkout directory and Compose project name so that restarts use the same state volume.

## Bootstrap the host

Use a dedicated non-root user with sudo access on Ubuntu x86-64. The installer accepts any Ubuntu version and checks the required hardware and dependencies. Enable hardware or nested virtualization, load KVM and reserve at least 10 GiB on the home and Docker filesystems. You need permission to register and install apps in both services. Run from the installation directory.

```sh
curl --proto '=https' --proto-redir '=https' -fL https://github.com/iktrnch/looma/releases/latest/download/install.sh -o install.sh
bash install.sh
```

The installer installs missing dependencies and applies the required daemon settings. Docker group membership grants root-equivalent access. If group membership changes, log out completely, sign in again and repeat the command. Both SBX client and daemon must be v0.57.0.

The installer checks Docker authentication and the global network policy automatically. It starts Docker sign-in only when authentication is missing or expired, and initializes the balanced policy only when the policy check fails. Existing valid policy is retained. If OpenAI credentials are missing, it starts OpenAI sign-in. Existing OpenAI API-key credentials are retained.

The installer atomically saves its deployment variables in a private `.env`. It also sets `COMPOSE_FILE=compose.setup.yml`, so plain `docker compose` uses onboarding without requiring a local PEM or settings file. Keep both files together. An existing `github-app.pem` is preserved and can be supplied through the wizard’s existing-app option. The installer downloads compose.setup.yml from the repository's main branch and explicitly pulls `ghcr.io/iktrnch/looma:latest`. A failed pull stops deployment, even if an older image is cached. Repeat execution preserves existing containers. On a remote host, run this on your own computer and leave it connected.

```sh
ssh -N -L 5662:127.0.0.1:5662 USER@HOST
```

Open <http://127.0.0.1:5662>. Read the setup token in a private terminal on the host and paste it into the wizard.

```sh
docker compose -f compose.setup.yml exec looma cat /var/lib/looma/setup/setup-token
```

## Connect the apps

1. Follow the [Cloudflare Tunnel or Caddy guide](webhooks.md). Publish only the two webhook paths on port 5661. Keep 5662 private. Enter the public HTTPS origin with no path. DNS must resolve publicly. Delivery checks wait until operations mode.
2. Select the intended workspace in Linear. Open the wizard’s [prefilled private app form](https://linear.app/developers/oauth-app-manifests), check the workspace, confirm creation and grant access to your teams. Copy the **client ID**, **client secret** and **webhook signing secret** into the wizard. Keep personal tokens out of this form. For an existing app, enable client credentials, grant `read`, `write`, `app:assignable` and `app:mentionable`, and subscribe to Issue, Comment and AgentSessionEvent at the displayed URL.
3. Choose a GitHub organization login or leave it empty for your personal account. Prepare the [GitHub App manifest](https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest) and confirm creation within ten minutes. The callback goes to your browser’s loopback address. After seeing confirmation, close that tab and select **Refresh installations**. Open the installation link, grant access to selected repositories and refresh again. If using an existing app, check the [permissions and events](../README.md#3-connect-linear-and-github) and supply the App ID, private PEM and webhook secret. Looma discovers installation IDs.
4. Select a team and repository. Leave the project at **Team default** to cover projectless issues and any project without an override. To override one project, select it and add a second mapping. Use each team and project combination once. The wizard uses each repository’s default branch. Confirm the six workflow selections for each team. Names may differ between teams. Todo must be unstarted, the three working states must be started, Done must be completed and Canceled must be canceled. Select distinct states. Ambiguous choices remain empty until you select them.
5. Select suggested check names or enter one per line. Suggestions use recent checks and statuses on the default branch. Verify that required checks also run on draft PRs. Leaving the field empty skips CI but retains independent review and human merge. Select **Add mapping** for each row, then **Save and validate**.
6. Run the checks. The default disposable sandbox check runs `codex --version`. Credential discovery does not verify a model request. To test a real request, explicitly authorize the optional smoke test using your model allowance. Skipped model checks and signed deliveries remain marked pending. Correct any reported problems and retry. Review and confirm the restart. Compose restarts the service automatically. Close the SSH forward and check for **Listening for webhooks** in the container logs. Verify authentic signed deliveries from both apps, then [delegate a test issue](../README.md#your-first-issue).

## Recovery and upgrades

- **An older installer downloaded the manual Compose file**. Rerun the updated installer. It backs up that file as `compose.setup.yml.manual-backup`, fetches the onboarding file and repairs managed `.env` selection. Then `docker compose up -d` uses the onboarding deployment.
- **Interrupted setup**. Reopen the local URL and enter the token again. Saved apps and mappings persist. If GitHub already created the app, refresh installations first. For an expired callback with no saved key, generate a new private key and webhook secret in that app and connect it as an existing app. After changing the public origin, update both apps and reconnect them.
- **A check fails**. Confirm that the same host user can access KVM, the daemon socket and the pinned SBX binary. Check installation approvals, default branch access and Linear team grants. Retry to clean up an interrupted probe. Inspect any reported worker before manual intervention.
- **Restart fails**. Run `docker compose -f compose.setup.yml ps -a` and `docker compose -f compose.setup.yml logs --tail 50 looma`. Correct the cause and use `docker compose -f compose.setup.yml start looma` if stopped. Setup stays disabled after confirmation. Restore a missing marker, settings or key from a consistent backup. Never remove the state volume to retry.
- **Managed upgrade**. Stop the existing controller and securely back up its complete state volume and installation directory. Keep the saved `.env`, Compose project name and deployment file. Pull the latest image explicitly before recreating. If the pull fails, stop and resolve registry access.

```sh
docker compose -f compose.setup.yml stop looma
# Take the backup before starting the new revision.
docker pull ghcr.io/iktrnch/looma:latest
docker compose -f compose.setup.yml up -d --force-recreate
docker compose -f compose.setup.yml logs --tail 50 looma
```

For rollback, stop the controller and restore the matching image and volume backup together. For an existing manual deployment, keep its configuration, PEM mounts, volume and `compose.yml`. Follow the [manual upgrade guide](../README.md#upgrades). A valid legacy configuration selects operations mode directly.

See the [release acceptance checklist](../ACCEPTANCE.md#guided-installation-acceptance) for the remaining live tests.
