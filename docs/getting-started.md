# Getting started

## Install Provider Router

Download the installer from your version's GitHub Release. Choose `x86_64` for an Intel or AMD computer and `aarch64` for an ARM64 computer, including an Apple silicon Mac.

| System | Installer | Open Provider Router |
| --- | --- | --- |
| Windows | Run `provider-router-windows-<arch>.exe`. | Choose **Provider Router** from the Start menu. |
| macOS | Open `provider-router-macos-<arch>.pkg`. | Open **Provider Router.command** in the Applications folder inside your home directory. |
| Linux | From the download directory, run `bash provider-router-linux-<arch>.sh`. | Run `~/.local/bin/provider-router` in your terminal. |

The Linux installer requires glibc 2.35 or later, as provided by Ubuntu 22.04 and Debian 12.

Run a newer installer to upgrade. It preserves your profile and startup choice. If the router is running, the installer stops it before replacing the executable and starts it again afterward. Finish active requests before installing an upgrade.

Run `provider-router --uninstall` to remove the executable and stop and unregister each profile using it. Profile data is retained by default. Use `--data-dir DIRECTORY --uninstall --delete-user-data` to also delete Router data from the selected profile.

## Set up a provider

1. Open Provider Router using the launcher or command above. Use the arrow keys and Enter or press the letter shown next to an action.
2. In **Providers**, discover an existing Codex login or add a provider manually. Install and sign in to Codex with `codex login` first. On Windows, choose the native installation or a named WSL distribution. A custom Codex home selects another existing profile. To add OpenRouter, paste your API key into the masked prompt.
3. Open the provider, choose which models and reasoning efforts to expose — or enable **Expose all models** to automatically expose every model from the provider's live catalog (including newly released models) — and enable the provider. You can also toggle this from the CLI with `provider-router providers expose-all <id>` and `provider-router providers expose-selected <id>`. The model catalog comes from the provider.
4. In **API access**, review the listener address, key requirement, and approved website origins. A new profile listens on `127.0.0.1:47831`. Use **Client keys** to issue a token if you enabled key authentication. Copy the token when it is displayed and share it only with its intended application.
5. Set your application's OpenAI API base URL to the listener address with `/v1` appended. OpenAI SDK clients can list models with `GET /v1/models` and use the returned model ID directly.

The account's profile is stored in the OS configuration directory under `provider-router-rust`. Use `--data-dir DIRECTORY` for a separate account-private profile. Linux uses a private local encryption key for the OpenRouter vault so the router can open it on a headless server. macOS uses Keychain and Windows uses Credential Manager. Router client keys are stored as hashes.

## Queue document extraction

In **API access**, leave **Simultaneous extractions** empty for unlimited extraction, the default. Enter a positive number to limit how many requests can extract documents at once. Additional admitted requests wait in order until a slot is free. Changes apply while Router is running. The API's file-size limits still apply.

Use `provider-router network set --document-extraction-limit 2` to set a limit or `provider-router network set --clear-document-extraction-limit` to return to unlimited extraction.

## Set the lifecycle

New profiles default to **Run on startup**. Opening the dashboard registers the executable with your account's startup service. Keep the executable at its installed path. For a command-line setup, `provider-router startup startup` performs the same registration.

The **Startup behavior** setting and its corresponding commands control when the router runs.

| Terminal setting | Command | When it runs |
| --- | --- | --- |
| Run on startup | `provider-router startup startup` | When your account's startup service runs. To start before sign-in on Linux, enable systemd user lingering for that account. |
| Keep running after open | `provider-router startup keep-after-open` | Starting when you open the terminal app, until explicitly stopped. |
| Run only while open | `provider-router startup while-open` | Until the last interactive terminal session closes. |

Use `provider-router serve` to start the listener in the foreground, `provider-router status` for its endpoint, or `provider-router stop` to stop the listener. Run `provider-router --help` for all scriptable commands.

GitHub installers use manual upgrades. The `provider-router status` command shows the worker and supervisor versions while the router is running.

## Connect Docker containers on the same Linux server

On a Linux Docker Engine host, use the default bridge's gateway IP to enable the additional listener. Start Provider Router in the foreground if it is not already running. A running Router applies the setting automatically.

```sh
bridge_ip=$(docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}')
provider-router network set --container-bridge-host "$bridge_ip"
provider-router serve
```

Add `--add-host host.docker.internal:host-gateway` to the client's `docker run` command or add this entry to the client's Compose service.

```yaml
extra_hosts:
  - "host.docker.internal:host-gateway"
```

Set the client's OpenAI API base URL to `http://host.docker.internal:47831/v1`, substituting your configured port if needed. The hostname needs to resolve to the configured bridge IP. If `host-gateway` resolves to another address, use the bridge IP directly or map `host.docker.internal` to that IP in the client container. If a host firewall filters traffic to the gateway, allow the client Docker subnet to reach that bridge IP and TCP port.

In the terminal dashboard, set **Docker bridge IP (Linux)** under **API access**. The address must be an RFC 1918 IPv4 or unique-local IPv6 address on the default Docker bridge (`docker0`) or a user-defined Docker bridge (`br-` plus the first 12 hex digits of its network ID). Other bridges, such as a LAN bridge, are rejected. The bridge listener only answers containers on local Docker bridge networks. Use `provider-router status` to see the active `container_bridge_endpoint` or a bridge error. If the address disappears, moves to another kind of interface, or its port is unavailable, loopback keeps serving and the router retries the bridge listener. Stop and supervisor handoff cover both listeners.

Clear the field in **API access** or run `provider-router network set --clear-container-bridge-host` to disable the bridge listener.

## Connect a hosted website

Add the website's exact origin, such as `https://app.example`, in API access. In the application, enter the loopback endpoint and its Router client key if key authentication is enabled. The application's connectivity test can check Router access and exposed models without spending provider inference usage. If access fails, check the origin, port, client key, and browser local-network permission.

Direct Codex access supports file and native keyring credentials. Use file credentials for WSL. If the router reports an uncertain credential refresh, renew the login in Codex before trying again.
