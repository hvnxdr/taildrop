# Security policy

Taildrop runs a network service that accepts offers from other devices and writes their files to disk, so security reports are welcome and taken seriously.

## Supported versions

Only the latest release gets security fixes. Taildrop is pre-1.0, so fixes ship in a new patch release rather than as backports. Update with `taildrop update`, or let the desktop and Android apps update themselves.

## Reporting a vulnerability

**Don't open a public issue.** Report it privately through [GitHub's private vulnerability reporting](https://github.com/hvnxdr/taildrop/security/advisories/new).

Please include:

- the affected version (`taildrop --version`) and platform
- what an attacker needs: tailnet membership, a trusted device, physical access, and so on
- steps to reproduce, or a proof of concept

Expect an acknowledgment within 7 days. Once a fix is released, the advisory is published with credit to the reporter, unless you ask to stay anonymous.

## Threat model

Taildrop assumes the network layer is [Tailscale](https://tailscale.com): WireGuard encrypts traffic between devices, and your tailnet's ACLs decide which devices can reach each other. Taildrop adds an application layer on top.

**What Taildrop provides**

- **Device identity.** Each device creates a persistent Ed25519 key pair (`identity.json` in the config directory). Its device ID is derived from the public key.
- **Signed offers.** Every offer is signed by the sender's key. The receiver checks the signature, and checks that the device ID matches the key, before doing anything else. Offers that fail either check are rejected.
- **Per-device trust.** Each sender has a policy: `auto-accept`, `prompt`, or `block`. Unknown senders fall back to the global `auto_accept` setting. The first key seen for a device is trusted from then on (trust on first use); keys aren't verified out of band.
- **Pull-based transfers.** The receiver downloads accepted files from the sender over HTTP, with Range requests for resume. A download that doesn't match the offered size is not saved. If the offer includes a SHA-256 digest, it is checked before the file is moved into place, and a mismatched download is deleted.
- **Safe file names.** Incoming names are reduced to their last path part, and `/`, `\` and NUL are replaced, so a file can't be written outside the download directory. A name that's already taken gets a ` (1)`, ` (2)`… suffix instead of being overwritten.

**What's in scope**

- Anything that lets a device write outside the download directory, overwrite existing files, or run code on the receiver
- Getting a file, link or text accepted without the receiver's consent when the policy is `prompt` or `block`
- Forging or replaying a signed offer so it is accepted as another device
- Crashing or hanging the receiver from the network
- Problems in the local control socket that the CLI and desktop app use to talk to the daemon

**Known limitations**

These are documented rather than hidden. Proposals and patches are welcome.

- **Auto-accept is on by default.** Any device that can reach port 7331 on your tailnet can deliver files without a prompt. To approve new senders by hand, run `taildrop config set auto_accept false` (or start the daemon with `--prompt`), then mark the devices you trust with `taildrop trust set <peer> auto-accept`.
- **No size or disk quota.** A file can be as large as its offer declares, so an accepted sender can fill the disk.
- **The sender picks the download URL.** An accepted offer carries a signed `sender_base_url`, and the receiver fetches from it. A malicious sender whose offer is accepted could point that at another address the receiver can reach.
- **Offers aren't checked for freshness.** Offers carry a timestamp and a unique ID, but the receiver doesn't yet reject old or replayed ones.
- **Falls back to all interfaces.** If no Tailscale IPv4 address is found at startup, the daemon binds to `0.0.0.0`, which exposes port 7331 on the local network. Pass `--bind` to pin the address.
- **Plain HTTP.** Transfers aren't encrypted by Taildrop itself and depend on WireGuard. Running Taildrop on a network without Tailscale exposes everything sent over it.
