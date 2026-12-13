# Privacy Policy

**dsh desktop** (`MochiNek0.DshDesktop`), the desktop app published at
<https://github.com/MochiNek0/dsh-desktop>

Effective date: 2026-12-13

## Summary

dsh desktop is a local desktop shell for the open-source `dsh` agent (DeepSeek
Harness). **It has no accounts, no analytics, no telemetry and no advertising,
and the developer runs no server that receives your sessions, credentials or
files.** Everything the app keeps is stored on your own computer. Data leaves
your computer only in the cases listed in "What is sent over the network"
below. Each one is either a plain version check or something you turn on
yourself.

## What is stored on your computer

The app keeps its own data in the operating system's per-user application data
folder (on Windows, `%LOCALAPPDATA%\ai.deepseek.dsh.desktop`). Only your user
account can read it:

| Data | Why | How long |
| --- | --- | --- |
| App preferences (`desktop.json`), such as notifications and remote-access settings | To remember your choices | Until you change them or uninstall |
| Paired devices list: a label taken from the device's browser user agent, the IP address it connected from, and the time it paired | Shown on the remote-access card so you can see and revoke devices | Until you revoke the device or a device session expires (30 days). You can choose to forget all pairings when the app exits. |
| Device-session signing key | Signs the cookie that lets a paired device back in | Until uninstall. Deleting it signs out every device. |
| Cloudflare tunnel token and hostname, only if you set up a Cloudflare named tunnel | To start your tunnel | Until you remove the tunnel in the app or uninstall |
| Backups made before an AI repair changes a file | So the repair can be undone | Kept in your dsh folder until you delete them |

Your **sessions, model provider credentials (API keys), `.env` file, plugins
and dsh configuration** belong to `dsh` itself and live in its own folder
(`$DSH_HOME`). dsh desktop starts `dsh` and reads or edits that folder only to
run it, import settings from the official DeepSeek Harness Desktop when you
agree to, and perform repairs you ask for. The app does not copy this data
anywhere else.

The list of recently used workspaces is kept in memory only. On Windows, the
operating system also keeps it in the taskbar jump list.

## What is sent over the network

1. **Update checks.** On start, the app downloads the release feed from
   `dsh-desktop.cc.cd` (a Cloudflare Worker run by the developer) and falls back
   to GitHub Releases. It downloads a signed mobile stylesheet from the same
   domain. These requests carry nothing beyond what any HTTP request carries:
   your IP address, a user agent and the requested path. The Worker stores
   nothing itself. Cloudflare keeps standard request logs for a short time, and
   the developer uses them only to keep the service working. If you accept an
   update, the installer is downloaded from `dl.dsh-desktop.cc.cd` or GitHub.
2. **Your AI model provider.** Your conversations, and the files and command
   output the agent reads, are sent by `dsh` to the model provider *you*
   configured, under that provider's own privacy policy. The optional AI repair
   assistant ("doctor") sends a diagnostic report to the same provider (or one
   you pick on the card). It runs only when you click it. Before the report is
   sent, known secrets such as API keys and tokens are removed from it.
3. **Plugins.** When you install a plugin, it is downloaded from the npm
   registry (or the mirror you configured). Plugins are third-party code and run
   under their own terms and privacy policies. This includes the "DSH Market"
   plugin, which is a separate, independently operated service.
4. **Remote access (off by default).** If you turn it on, the app opens a
   gateway so that your own phone or other device can use the dsh session on
   this computer. That device must scan a one-time QR code, and you must then
   approve it on the desktop. Traffic goes directly between your devices over
   your local network, over Tailscale if you use it, or over **your own**
   Cloudflare account if you set up a tunnel. The developer cannot see or
   receive that traffic. You can disconnect any device at any time from the
   remote-access card.

## What we do not do

- No analytics, crash reporting, telemetry or tracking of any kind.
- No sale or sharing of personal data. The developer never receives your
  sessions, credentials, files or paired-device information.
- No accounts or sign-in with the developer.

## Your choices

- Turn off remote access, or revoke any paired device, from the app.
- Delete the app's data folder listed above to remove everything the app
  stores. The uninstaller also offers an option to delete it. Your dsh folder (`$DSH_HOME`) is left alone so
  your sessions survive. Delete it yourself if you want those gone too.
- Decline updates when the app asks before downloading.

## Children

The app is a developer tool and is not directed at children under 13.

## Changes

Changes to this policy are made in this file. Its full history is public in the
repository's commit log. The effective date above is updated with each change.

## Contact

Questions: open an issue at <https://github.com/MochiNek0/dsh-desktop/issues>.
For security or privacy-sensitive reports, use private reporting:
<https://github.com/MochiNek0/dsh-desktop/security/advisories/new>.
