---
name: vault
description: "Owns secrets storage and online accounts: KeePass (.kdbx) vault via the stateless `vault` CLI (passwords, TOTP seeds, recovery codes, passkeys, `sudo` entry, database location/sync) plus signing in end to end (browser sessions, 2FA/verification codes via SMS/email/WhatsApp/iPhone Mirroring, password resets), account setup (new sign-ups, TOTP/email 2FA, replacing SMS/passkey/federated logins, recovery phones/emails), naming/merging entries, stale accounts, and vault audits (`accounts`, `recent-codes`, `wifi-join`). Use for \"log in\", \"sign in\", \"2FA\", \"verification code\", \"password reset\", \"new account\", \"sign up\", \"set up 2FA\", \"hard to log in\", \"account security\", \"audit my accounts\", \"clean up the vault\", \"close old accounts\", or reading/storing/rotating credentials."
metadata:
  opencode/autoinvoke: true
---

# Vault

A KeePass-compatible `.kdbx` database read and written by the `vault` CLI. The
master password lives in the macOS Keychain under the service `OpenCode Vault`,
keyed by the vault path, so opening is silent and nothing is typed. There is no
MCP server: every command is one short-lived process, and the vault is opened
and closed on each call.

The CLI is installed as `vault` on `PATH` (a wrapper around
`~/code/proj/polymux/cli/vault/bin/vault`). On another device, resolve its installed
CLI path.

## Database location and iCloud Drive

Use these commands for location setup:

```sh
vault path                         # effective path, source and configFile; no credential access
vault path --set /absolute/vault.kdbx # update local config only; does not move the database
```

Prefer `path`, not `status`, when only inspecting location: `status` checks the
master password through Keychain. `path` never opens the database or accesses
credentials. The setter preserves unknown JSON fields, writes atomically with
mode `0600`, and refuses malformed/nonobject config, symlinks and nonregular
config files. It leaves existing config-directory permissions unchanged.

Resolution order:

1. A nonblank `path` in `~/.config/opencode/vault.json`.
2. The `VAULT_FILE` environment variable.
3. The default `~/Library/Application Support/vault/vault.kdbx`.

Use an absolute path in configuration: the CLI does not expand `~` or `$HOME`
inside JSON. Other commands silently fall back on invalid configuration;
`vault path` reports a warning. Check its reported path/source before use.

For this user's synced vaults, prefer `iCloud Drive/Vault/vault.kdbx` when
explicitly configured. Each Mac needs its own local configuration. After
approval to change the location, use:

```sh
vault path --set "$HOME/Library/Mobile Documents/com~apple~CloudDocs/Vault/vault.kdbx"
```

- Sync the encrypted `.kdbx` file, not the master password or local config.
  Each device needs a secure unlock setup. The macOS Keychain entry uses service
  `OpenCode Vault` and the exact local database path as its account identifier;
  changing the path changes the lookup. Do not assume unlock setup syncs.
- Changing this skill or the config does not move an existing database. Ask
  before changing an existing vault's configured location, migrating it, or
  changing unlock setup. Never overwrite an existing destination or delete
  the source as cleanup without approval.
- For an existing synced database, do not use `create` or `change-password` merely
  to register it on another device: those commands create or re-encrypt a vault.
- Ensure the latest file is downloaded locally before use. Use one writing
  device at a time and wait for iCloud sync before switching. The CLI does not
  merge concurrent edits; stop on sync conflicts rather than choosing a copy
  or overwriting automatically.

## Rules

1. Secrets are now returned to you directly. Never repeat a value in a summary,
   a file, a commit, a log or a memory; use it and drop it.
2. Prefer passing a secret to a program without echoing it: `vault run` execs a
   command with the entry's fields in the environment.
3. Ask before `delete` and `destroy`. `destroy` also requires the vault path
   typed out as `--confirm`.
4. `put` changes only the fields passed, so adding a TOTP seed does not clear a
   password. Ask before storing a secret you did not generate.
5. Every command prints JSON to stdout; `get --raw` and `totp --raw` print the
   value alone. Diagnostics go to stderr and a non-zero exit means it failed.
6. A secret never reaches your output. Read it with `--raw` and pass it straight
   to its consumer: `deploy --password "$(vault get TITLE --field password
   --raw)"`, `verify "$(vault totp TITLE --raw)"`. Without `--raw`, `vault get`
   prints the whole entry as a pretty-printed JSON object, so piping it into a
   field or an argument passes the wrapper along with it. Never run a read bare,
   with `2>&1`, or into `head`, `cat` or a log.
7. Never dump the vault. `vault list` prints one record per entry, so find an
   entry by filtering it (`vault list | jq -r '.entries[].title' | grep -i NAME`)
   and read only that entry with `get`. `list` leaves out notes (they can hold
   recovery codes) and field values; read those for one entry with `get --field
   notes --raw` or `fields TITLE`, straight into the consumer. Scripts that must
   parse notes in-process pass `--include-notes` (`accounts` does); `--include-fields`
   adds own-field values for the autofill host. Never print either to the transcript.

## Reads

```sh
vault path                                    # location metadata, no Keychain access
vault status                                  # path, exists, passwordAvailable
vault list                                    # titles, usernames, urls, which factors each holds, field names; never notes, field values or a secret
vault get <title>                             # password + username
vault get <title> --field username            # username
vault get <title> --field totp-seed           # the stored seed
vault get <title> --field recovery            # recovery codes
vault get <title> --field notes               # notes
vault get <title> --field url                 # stored URL
vault get <title> --field username --raw      # just `person@example.com`, no JSON
vault totp <title>                            # current code + secondsUntilExpiry
vault totp <title> --raw                      # just the six-digit code
vault recovery-codes <title>                  # recovery codes as a list
vault fields <title>                          # the entry's own fields, protected ones included
```

`--raw` on `get` or `totp` prints the value alone, which is what a form field or
a command argument needs: capture it as in rule 6.

An entry may hold no password because the site is OAuth- or passkey-only; read
`--field notes` for the provider and identity before concluding nothing is
stored.

## Writes

For account entries, prefer the backed-up `accounts put` / `accounts delete`
wrapper in [references/accounts.md](references/accounts.md) over calling
`vault put` / `vault delete` directly. Low-level `vault` commands:

```sh
vault put <title> --username u --password p --url https://... --notes "..."
vault put <title> --totp-seed JBSWY3DPEHPK3PXP     # bare seed or otpauth:// URL
vault put <title> --recovery-code AAAA --recovery-code BBBB
vault put <title> --password-stdin                  # read the password from stdin
vault delete <title>
vault create --password-stdin                       # new empty vault, refuses overwrite
vault change-password --next-stdin                  # re-encrypt + update Keychain
vault destroy --confirm "<the vault path>"
```

Pass `--password-stdin`/`--next-stdin` when a value should not appear in the
process list or shell history.

## Addresses and cards

An entry can hold fields of its own: `--field NAME=VALUE` (shown by `list`) and
`--secret-field NAME=VALUE` (stored protected, listed by name only, read back with
`vault fields`). An empty value removes a field. Herdr's browser panes fill
checkout forms from entries that use these names:

```sh
vault put "Home address" --field name="A Person" --field organization="..." \
  --field street="1 Main St" --field street2="Apt 2" --field city=Springfield \
  --field state=IL --field postcode=62701 --field country="United States" \
  --field phone="+1 555 0100" --field email=a@example.com
vault put "Visa" --field cardholder="A Person" --field expiry=08/29 \
  --secret-field number=4111111111111111 --secret-field cvc=123
```

An entry with `street` or `postcode` is an address; one with a secret `number` is
a card. Card numbers and security codes are secrets: ask before storing ones you
did not generate, and never repeat them.

Some sites have no password to store because they are OAuth- or passkey-only.
Keep an entry anyway and record how to sign in with `--notes`, for example
`--notes "Sign in with Google — carl@gmail.com"` or a note that the passkey
lives in iCloud Keychain.

## Passing a secret to another command

`vault run` opens the vault and execs a command with the entry's fields in the
environment, so a value never has to travel through you:

```sh
vault run GitHub -- ./deploy.sh
```

It exports whichever of these exist: `VAULT_TITLE`, `VAULT_USERNAME`,
`VAULT_PASSWORD`, `VAULT_URL`, `VAULT_NOTES`, `VAULT_TOTP`,
`VAULT_TOTP_SEED`, `VAULT_RECOVERY_CODES`. The child inherits stdio and its exit
code becomes `vault`'s.

## Accounts and signing in

Signing in end to end, fetching 2FA / verification codes (`recent-codes`,
`hub`, iPhone Mirroring + `wifi-join`), password resets, account setup, vault
audits (`accounts audit`), naming/merging (`accounts names`), and backed-up
writes (`accounts put` / `accounts delete`) live in
[references/accounts.md](references/accounts.md), with
[references/google-signin.md](references/google-signin.md) and
[references/iphone-mirroring.md](references/iphone-mirroring.md). Helper CLIs
(`accounts`, `recent-codes`, `wifi-join`) live in this skill's `scripts/` and are
linked onto `PATH` by cstack.

## Root commands

`vsudo` (run as root with the vault's `sudo` entry) lives in cstack's `context` skill (`macos-dialogs` reference).

## Passkeys (agent sign-in)

Agents may attempt a passkey step or a captcha/bot challenge, depending on the scenario, at most twice; after the second failed attempt, hand it to the user with the exact tab or window and what to do. Touch ID itself and a driver's first approval always go to the user.

In Helium, Vault Autofill normally asks for Touch ID. For an
agent sign-in, grant the next vault request before opening the prompt:

```sh
vault passkey allow --rp github.com              # next sign-in on github.com, within 120s
vault passkey allow --rp github.com --register   # next "save a passkey" instead
```

Use Cua over CDP to click the site's passkey or sign-in button in the bound
tab. If attachment is unsupported, hand the exact tab and action to the user. A
"Save a passkey in your vault?" sheet from the extension sits in a closed
shadow root: take a screenshot and click Save by position
(`browser_click`, CSS pixels). A grant is for one relying party, is used
once and expires (`--seconds`, at most 600); without one, Touch ID is asked as
usual. Registering on a real account still needs the owner's OK
(below).

Outside Helium, a stored passkey can complete a sign-in in a Chromium browser
driven over CDP (default `http://127.0.0.1:9333`, `--cdp`/`VAULT_CDP`):

```sh
vault passkey use --rp google.com --target accounts.google.com &   # rpId is the registrable domain, not the page host
# wait for its {"ready":true,...} line, then click the site's "Use passkey"/sign-in button
```

Run it in the background, wait for the `{"ready":true,...}` stdout line, then
click the site's passkey or sign-in button in the same browser. It exits 0
after the assertion printing `{"used":true,...}` and saves the new sign count;
registering works the same with `register` (`--rp`, then click) and saves the
new passkey as a new entry. `--target <url substring>` (or `--target-id`) picks
the page when more than one is open, and `--timeout` defaults to 120s.

The virtual authenticator lives only while the command's CDP connection is
open, and Chrome resets virtual authenticators on a page whenever any DevTools
client detaches from it. Drive the page from one persistent connection
(Playwright `connectOverCDP` is fine); do not open and close short-lived CDP
clients on that page during the ceremony.

`vault passkey list` shows stored passkeys without key material; entries hold
the `KPEX_PASSKEY_*` KeePassXC fields plus `VAULT_PASSKEY_SIGN_COUNT`. Private
keys are never printed; the key is handed to the browser only for the ceremony.
`vault passkey import` stores a passkey manually from a PKCS#8 PEM on stdin.
`vault passkey create` and `vault passkey sign` (JSON on stdin, no CDP) are what
Herdr's browser autofill uses after Touch ID; agents don't need them, and they
follow the same rule below.
Registering a passkey on a real account changes that account's security
settings; get the owner's explicit OK for each account before registering.
Verified on webauthn.io with CloakBrowser.

## Maintenance

```sh
vault skills status|install|uninstall    # link this skill into each detected agent
```

`vault skills install` symlinks this pack into every agent found on the machine
and never replaces a link or file it did not make.
