# Accounts

One owner for signing in, getting past the checks, and changing accounts so
signing in is easy next time. Finish a login end to end: everything it usually
needs is reachable from the Mac the user sits at (the instructions name it and
their browser), so look before you ask. Ask only for what none of these sources
has, and say which you checked.

The helper CLIs (`accounts`, `recent-codes`, `wifi-join`) come from the vault repo
and are linked onto `PATH`. Secrets storage is the `vault` CLI in [SKILL.md](../SKILL.md);
bridged messaging is the `hub` skill.

## Signing in: order of attack

1. **Existing session first.** If the user is signed in to the site in their
   browser, reuse it (no 2FA, no lockout risk). Use the browser the instructions
   name and its own session. Sign in there with the vault if needed; don't
   extract or transfer a session from another browser.
2. **Credentials:** `vault list` (filtered to the title, never printed whole) finds the entry; `vault get TITLE --field
   password|username --raw` and `vault totp TITLE --raw` print the bare value.
   Pass it straight to the thing that uses it and never echo it:
   pipe `vault get TITLE --field password --raw` into the page driver's fill-from-stdin. Without
   `--raw`, `vault get` prints JSON and a form gets the wrapper along with the
   secret.
3. **Codes sent to the user:** trigger the code, wait about 10 s, then run
   `recent-codes [MINUTES]` on the Mac that gets the phone's SMS (it reads that
   Mac's `~/Library/Messages/chat.db`, so not another machine; needs Text Message
   Forwarding). It also reads every himalaya inbox, takes about 5 s, and marks
   anything that looks like a code. Run again if nothing came yet.
4. **WhatsApp or other chats:** `hub search "code" --days 1`, or `hub messages`
   on the sender's room. Slower (up to a couple of minutes); use it when the site
   says the code went to WhatsApp.
5. **On the phone itself** (app approval, "was this you?", authenticator app,
   in-app code): iPhone Mirroring on the user's Mac, if the instructions allow
   it. Read [iphone-mirroring.md](iphone-mirroring.md) first
   (it covers Wi-Fi isolation and `wifi-join`).
6. **Password reset:** if the stored password is wrong and the reset email goes
   to an inbox himalaya reads, do the reset yourself with the password policy below, save it with `accounts put TITLE --password-stdin`, tell the user.
7. **A CLI's token in the OS keychain.** A tool that keeps its token in the
   keychain can't be read over ssh or a non-GUI session: it fails with
   "keychain"/"no keyring"/"failed to fetch token". Switch it to file storage
   with the tool's no-keyring variable (`NOTION_KEYRING=0`, `KEYRING_BACKEND=file`;
   `--help` names it), then use its headless two-step login: have it print the
   authorisation URL, open that in an agent-owned page with the browser driver
   the instructions name, approve, let the waiting CLI finish. Persist the variable
   where the shell reads it (`~/.zshenv`) and record the token's path in the
   instructions.

If a login requires an interactive challenge or a different browser, use the
browser policy in the instructions. For an explicitly needed separate desktop
browser, see [google-signin.md](google-signin.md).

## Sign-in rules

- **Attempt budget** (try, never spam):
  - Passwords: try each candidate the vault has for that account once (the
    stored one first, then other entries for the same site or username), then
    stop and tell the user. No guessing.
  - For passkeys and captcha/bot challenges, follow the [passkey rule](../SKILL.md#passkeys-agent-sign-in).
    Never exceed two attempts, even if half the site's limit is higher.
    If the site limits tries, stop sooner at half the limit rounded down.
    For other limited steps, use half the stated limit rounded down or two
    attempts if unstated. Then hand off or stop.
  - A code that fails once: fetch a fresh one, don't retry the old one.
- Cookies and session tokens are live credentials; leave browser sessions in
  the browser where they originated.
- Drive web pages in the background through the browser-control tool the
  instructions name, in a page of your own. Use `context windows` and
  window-scoped native `ladder` actions for browser chrome and other apps, `context` (its
  `macos-dialogs` reference) for native prompts, and desktop control for page
  content only when the task explicitly needs an external browser. Never
  `open -a <browser>`, `open URL` or osascript `activate`: they bring the
  browser to the front over what the user is doing.
- After a login works, fix the vault entry if it was wrong (username, password,
  notes such as the real handle), so next time is one step.

## Target configuration

Keep authentication simple. In this order (what agents can use without the user):

1. **A password alone**, in the vault (see Passwords below): `accounts put TITLE --password-stdin`.
   Don't add or turn on a second factor unless the site forces one.
2. **If a second factor is forced:** TOTP with the secret in the vault
   (`accounts put --totp-seed`, so `vault totp TITLE` answers it), or email codes to an inbox
   himalaya reads. Neither depends on a device or a person.
3. **Passkeys** only when nothing else is offered (`vault passkey`, fiddlier).
4. **SMS or a phone number** last, and never for a shared account.

**Shared accounts** (company or team ones, `team@` addresses; the patterns are
`shared` in `~/.polymux-hub/labels.json`) must never depend on one person's
phone or passkey: a vault password plus vault TOTP or a shared inbox, so any
teammate or agent can sign in.

**Record whether 2FA is enforced** as a line in the entry's notes, `2fa: off`,
`2fa: on` or `2fa: forced`, whenever you check the account's security page (add
the line with `accounts put TITLE --append-notes "2fa: off"`). Unknown is a low-rank "check"
item. A registered authenticator on a site with 2FA `off` is not enforced, so
there are no recovery codes to miss.

Recovery codes, when 2FA is `on` or `forced`, always go in the vault entry (`--recovery-code`, or the notes
when there are many). Never remove a factor the user already uses (their phone,
a passkey, a TOTP already added) unless they ask; flag it instead. A TOTP that
is registered but not enforced (`2fa: off`) is left as it is.

Entry titles: the brand as people say it (CommBank, Wise, GitHub), not the
domain. A service with one account is just `Service`. When two or more entries
share a service, each becomes `Service - Label`, with the shortest label that
tells them apart (Personal, Live, Kinnov, Team, Main, or a short id when nothing
else does); adding a second account later means relabelling both then. The
domain and login live in the URL and username fields, never in the title (and
never a password-like string). The user's email-to-label rules are in
`~/.polymux-hub/labels.json` (the user's config, never committed to a repository;
`{"email_labels": [{"match": regex on the login, "label": ...}], "shared": [regex on the login of shared accounts], "brands": {domain: name}}`).

## Writing to the vault

Change the vault **only through the helper**: `accounts put TITLE ...` (create or
update; `--password-stdin`, `--username`, `--url`, `--totp-seed`,
`--recovery-code`, `--field`, `--notes` to replace, `--append-notes` to add a
line) and `accounts delete TITLE` (only with the user's approval). Never call
`vault put` or `vault delete` yourself; `accounts names --apply` uses the same
path. Before every write the helper copies the real vault file (following the
iCloud symlink) to `~/.cache/accounts/backups/<timestamp>.kdbx`, checks the copy
(size, hash, KeePass header) and refuses to write if that fails; it prints the
backup path. It also unwraps notes: `vault get --field notes` returns JSON, and
the helper never stores that wrapper. Reading stays with `vault get`.

## Passwords

The user deliberately uses one password they can remember across their own
accounts: "for my own access it's best to use passwords I can still remember."
So:

- Never flag, rank or recommend fixing reuse, or a password being short or
  common; don't propose rotating or uniquifying.
- A personal account gets the user's usual password (the vault entry the
  instructions or the wiki name, or the most-used one in the vault), not a
  generated one. If the site rejects it, use the nearest variant it accepts and
  say so in the entry's notes.
- Shared or team accounts get their own password, since other people use them
  (generated is fine; ask if unsure whether an account is shared).
- A password reset follows the same rules.

## Audit

Check `ops recent accounts/audit --within 1d` first (the `cstack` skill) and reuse a fresh report; after
an audit run `ops record accounts/audit --summary "N to change, M stale"`.

```sh
accounts audit [--top N] [--json] [--offline]       # read-only; prints no secret
accounts audit --stale [--mail] [--retired a,b,c]   # adds likely-stale accounts with evidence
```

It lists the factors each entry has (password, TOTP, passkey, recovery codes,
SMS or federated notes), whether the site supports TOTP and email codes, and
ranks what to change by importance (identity, dev and cloud, money, messaging)
plus gap, in this order: shared accounts tied to one person's phone or passkey,
no password stored, "Sign in with" or passkey-only logins, sites forcing SMS,
missing recovery codes (only where 2FA is `on` or `forced`), 2FA state unknown
(low), duplicates. It never asks for TOTP on a site that
doesn't force it. Password reuse is one summary line (a count, salted
in-memory hashes), never a finding.

Site support comes from `~/.polymux-hub/sites.json` (known sites, tiers, notes), then the public
[2fa.directory](https://2fa.directory/api/v3/tfa.json) dataset (cached a week in
`~/.cache/accounts`; nothing personal is sent). Sites still marked "check":
open the directory entry or the site's security page. Add what you learn to
`~/.polymux-hub/sites.json`.

Before `--stale`, read the wiki (read-only) for retired projects, removed tools
and services the user dropped, and pass them as `--retired`. Evidence is a name
match, a notes line saying not created or abandoned, a domain that no longer
resolves, no mail from the site in a year (`--mail`, searched in the login's
mailbox), or a duplicate. Evidence is not proof: it is a proposal.

## Names, merges and clean-up

```sh
accounts names [--write PLAN.json]    # proposed titles: old, new, why; merges for duplicates; unclear ones
accounts names --apply PLAN.json      # dry run; add --yes only after the user approved this plan
```

Duplicates (same site and login) merge into one entry: every secret is kept,
recovery codes are unioned, notes joined, extra URLs go in a `urls` field. When
two copies hold different passwords or TOTP seeds, the one with a TOTP seed
wins and the other is kept in a protected `old-password-N` / `old-totp-seed-N`
field; the plan shows each conflict. `--apply` writes through the helper (a verified backup before each write), writes the new entry, verifies its password,
username, seed and codes read back identical, and only then deletes the old
titles. Put approved stale entries in the plan's `delete_entries`.

**Closing an account on a site is irreversible.** Only with the user's explicit
approval for that specific account: sign in (above), walk the site's deletion
page in a background tab or the real-browser window, and delete the vault
entry afterwards. Deleting an entry for an account that is already gone needs
the same plan approval but no site step.

## Changing an account

1. **Where.** Use an agent-owned page in the browser the instructions name.
   When the task explicitly needs a separate desktop browser, use
   [google-signin.md](google-signin.md).
2. Sign in with the vault (above). Take it one account at a time.
3. Only when the site forces a second factor (or the user asks): open its security page and start the authenticator-app setup. Choose
   "can't scan, enter a key" and read the setup key from the page.
4. **Store the seed before confirming**: `accounts put TITLE --totp-seed KEY`. Then
   `vault totp TITLE --raw` and enter that code on the site to confirm. If the site
   rejects it, fetch a fresh code once; do not keep retrying (attempt budget above).
5. Save the recovery or backup codes the site shows: `--recovery-code` each, or
   append to the notes. Confirm with `vault recovery-codes TITLE`.
6. Verify with a fresh `vault totp TITLE --raw` on a clean sign-in step where the site
   allows, then add a line to the entry's notes: date and what changed.
7. Tell the user what changed. Stop and report anything unexpected (a new
   device alert, an unfamiliar prompt, a code that never arrives, a passkey or
   phone approval only their device can answer): put the exact window in front of
   them, say what to do, and wait.

Each case:

- **New sign-up:** use the user's usual password (see Passwords) and a mailbox himalaya reads; add TOTP only if the site forces it. Store the entry as `Service - Label` right away.
- **SMS to TOTP:** when a second factor is forced or the account is shared, add
  the authenticator beside the phone; leave the phone as a fallback unless asked.
- **Passkey-only or "Sign in with Google/Apple":** set a password in the site's
  security settings (often "set password" or "forgot password" by email) and store
  it. Keep the federated login working.
- **Recovery phones and emails:** list them on the security page; remove only
  ones that are dead or stale (an old phone number, a closed mailbox) and only
  after the new factor is verified. Keep a recovery email himalaya reads.

## Change rules

- Secrets only travel pipe to command, never into a summary, log or commit.
- One account per change; verify before moving on; report each.
- Don't change accounts that were not asked for. An audit proposes; the user
  approves the list.
