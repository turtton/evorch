# Discord intake: setting up a real bot

This guide is for the person who runs evorch and wants one project to watch one
Discord channel. It follows [ADR 0047](../intents/evorch/decisions/0047-project-discord-integration.md)
(Phase 1).

**Verification status.** Every statement about evorch here was checked against the
code on `main`. Statements about Discord's own side (Developer Portal menus, the `bot`
invite scope, the Send Messages permission bit) come from Discord's documentation,
not from the code. **Nothing was run against a real Discord server, a real bot token
or a real OS keyring.** Where the code does not settle something, the text says
**Unverified** and [Unverified and not found in code](#unverified-and-not-found-in-code)
collects those points. Work through the [live check](#10-live-check-with-a-real-token)
once and correct this page where reality differs.

## What it does and does not do

- A running core polls **one ordinary text channel** over Discord's REST API every
  30 seconds. There is no Gateway connection and no resident relay.
- New human posts become **body-less notices** ("Discord 新着あり" plus an opaque
  reference, your priority label and whether the bot was directly mentioned) in a
  dedicated **intake thread**. The notice never carries message text.
- The intake agent has exactly two tools, `discord_read` and `discord_reply`. It has
  no shell, files, web, MCP, skills or delegation.
- Replies go out only if you set `auto_reply = true`, or if you approve one reply
  at a time. What an author writes, claims or mentions never grants permission.
- Not supported: DMs, Discord threads, other channels, attachments, embeds,
  moderation, editing or deleting messages.
- Polling is not a reason to keep the core alive. While the core is stopped (or has
  exited because it was idle) nothing is received; the channel is caught up, within
  limits, the next time the core runs.

## 1. Decide before you enable

Enabling the binding needs `content_disclosure_confirmed = true`. That flag
means you have checked the following (ADR 0047 §5):

- The channel is dedicated, and its participants have been told that an AI agent
  reads it.
- Text you read through `discord_read` stays in the intake conversation and is sent to
  your model provider on later turns, **including any fallback provider**. Check
  the provider's retention and training terms and how you would handle a deletion
  request. evorch does not delete text it already sent, and blocking an author
  later does not rewrite the history already sent.
- Replies sent with `auto_reply = true` are **not** reviewed by you one by one.
  Do not write non-public information into the intake thread.

## 2. Discord Developer Portal

1. Create an application and add a Bot.
2. Under **Bot → Privileged Gateway Intents**, turn on **MESSAGE CONTENT INTENT**.
   - evorch does not open a Gateway connection, but without the intent Discord
     returns empty message text.
   - On connect evorch reads the application's flags and refuses to run unless the
     `GATEWAY_MESSAGE_CONTENT` or `GATEWAY_MESSAGE_CONTENT_LIMITED` bit
     (bits 18 and 19) is set.
3. Invite the bot to the guild with the `bot` scope.
4. Give the bot only these permissions, **limited to the one channel** (a channel
   permission overwrite is fine):
   - View Channel
   - Read Message History
   - Send Messages
   - Administrator, management permissions and Mention Everyone are not needed.
     A bot with Administrator works, but do not grant it.
   - The three permissions as one integer are `68608` (`1<<10`, `1<<11`, `1<<16`).
     The View Channel and Read Message History bits come from the code; the Send
     Messages bit (`1<<11`) comes from Discord's documentation.
5. Collect these IDs (Discord → Settings → Advanced → Developer Mode, then
   right-click → Copy ID):
   - guild (server) ID
   - channel ID
   - the bot's user ID
   - user IDs and role IDs you want to write rules for

On every connection (not on every poll), evorch calls Discord to verify that:

- the token belongs to a bot and its user ID equals `bot_user_id`;
- the channel is a plain guild text channel (type 0) of `guild_id`;
- the MESSAGE CONTENT flag is set;
- from the guild roles, the bot's roles and the channel's overwrites, the bot can
  View Channel and Read Message History.

**Send Messages is not checked.** A missing permission shows up as a `403` on the
first reply, which stops replies (see [Stops](#what-stops-replies-and-how-to-re-enable-them)).

## 3. Put the bot token in the OS keyring

Enter the token in **Project settings → DISCORD → BOT TOKEN** (the GUI is the usual way).
It is stored **only in the OS keyring**; evorch never writes it to a file, the
configuration, the database, an event or a log, and the field is cleared as soon as
it is sent. You can still store it yourself with your OS's credential tool (below),
for example when the GUI is not available.

**In the GUI.** The token field is write-only and its value is never shown again.

1. Paste the **bare token** and press **Store token**. Before anything is written
   the core asks Discord who the token belongs to (`GET /users/@me`, over HTTPS, no
   redirects) and refuses a token that is not a bot's, is rejected (`401`), or when
   Discord cannot be asked (rate limit, network). A refused token changes nothing.
2. The bot's user ID shown in the form is **read from that answer**; you never type
   it, and the field is read-only.
3. **Replace** stores a new token for the same bot (for example after rotating it in
   the Portal). A token of a **different** bot is refused and the stored one is kept:
   to change the bot, edit `bot_user_id` and the credential in the Config file.
   **Remove** asks for confirmation and deletes the keyring entry.
4. Storing a token does not create a binding and does not connect. Save the settings
   (disabled first), then turn **Enabled** on. A token operation never lifts a stop.
5. The account (keyring entry) is named by the core for a new binding
   (`discord-<id>` derived from the project root, shown in the form). An existing
   hand-written binding keeps its own account.
   **Store, Replace and Remove overwrite or delete whatever is under the account, whoever put
   it there.** The old value is never read, shown, logged or sent anywhere; the only thing
   the GUI protects is that a previous token is not displayed. **Check keyring** only asks
   whether a token is there.
   If another binding or a provider uses the same keyring account, the form lists them
   (`binding <name>`, `provider <name>`) and asks first (**Store for all**, or the Remove
   confirmation); the change then applies to all of them. If that list changes meanwhile,
   the operation stops and nothing is changed.
   The first **Save** of a project with no binding yet uses the token that is in the keyring
   now to name the bot (`GET /users/@me`); if there is none, store one first.
   If a **provider** refers to that same keyring account, the value is not read or sent to
   Discord at all: the Save is refused and you give the Discord binding another account
   in the Config file.
6. A binding that an `include`d file defines (even in part) is **read-only** in the form.
   Only a token of the **same** bot can be stored or replaced, and removal asks for
   confirmation; everything else is edited in the file that defines it, which the form
   names.

- evorch reads **only the OS keyring**. There is no environment variable, TOML,
  file or database fallback. A locked, missing, unsupported or cancelled keyring
  stops the connection.
- The binding names an *account*; the keyring *service* is always `evorch`.
  - The account is 1–128 ASCII letters, digits, `-` or `_`, and cannot start with
    `__`.
  - evorch's general credential store also uses the keyring service `evorch`
    (`crates/sandbox/src/keychain.rs`), with its own account names. Pick an account
    that cannot clash with those, such as `discord-<project>`. Two entries with the
    same attributes make the lookup ambiguous and the read fails.
- Store the **bare token**. evorch adds the `Bot ` prefix itself. A value that is
  empty, longer than 256 bytes, or contains anything other than visible ASCII
  (spaces, newlines, a pasted `Bot ` prefix) is rejected as malformed.

### Linux (Secret Service)

The keyring crate's Secret Service store looks an item up by exactly two attributes,
`service` and `username` (the `target` attribute is not used, and it creates new items
in the `default` collection). So the entry is:

```sh
secret-tool store --label='evorch discord' service evorch username discord-main
```

Replace `discord-main` with your account. `secret-tool` prompts for the secret
on its standard input. Type or paste the token at the prompt: do not put it on the
command line, in an environment variable or in shell history.

- A Secret Service provider (GNOME Keyring, KWallet, ...) must be running, unlocked
  and reachable over the session D-Bus from the process that runs the core.
- **Unverified:** whether `secret-tool` stores a trailing newline when the secret
  comes from a pipe or the prompt. If it does, evorch rejects the value as
  malformed. To check without printing the token, compare the byte count:
  `secret-tool lookup service evorch username discord-main | wc -c` must equal the
  token length.
- Delete the entry with `secret-tool clear service evorch username discord-main`.

### macOS and Windows

The code uses the platform's native store through the keyring crate (macOS Keychain
generic password; the crate also has a Windows store). **Unverified:** the exact
`security add-generic-password` invocation for macOS, and whether evorch with Discord
works on Windows at all. On macOS the pair should be service `evorch` and account =
your account.

## 4. Write the binding in `config.toml`

Where the file lives (the same directory also holds `sidebar.json`):

- `$XDG_CONFIG_HOME/evorch/config.toml`, otherwise `~/.config/evorch/config.toml`.
- `evorch-core --config-dir DIR` uses `DIR/config.toml` instead.
- Files named by the root `include` list of that `config.toml` are read too, in
  list order (a glob in file-name order), and a later file overrides an earlier
  one. A `config.d` directory is not read unless the list names it, for example
  `include = ["config.d/*.toml"]`. Keep the whole binding in **one** file.

Only the **user** layer counts. A project's `.agents/evorch/config.toml`,
`EVORCH_*` environment variables, CLI overrides and agent tool arguments cannot
enable or change a binding.

**The GUI way:** Project settings → **DISCORD** has a form for the guild ID, channel ID, intake
thread ID, the disclosure consent, **Enabled** and **Reply automatically** of the project's
single binding. **Save Discord settings** writes only those keys of the main `config.toml`
(users and roles, comments, other bindings and unrelated settings are not rewritten; the
form shows only how many author rules exist and links to the Config file). A new binding is
saved with `enabled = false` and `auto_reply = false`; its name (`p-<id>`) and `project_root`
(the project's canonical root) are chosen by the core. **Enabled** is a separate switch with its
own save, and turning it on needs the consent. The intake thread is the evorch thread ID typed
in (see section 5); the form offers no list and no "new thread" button.

The same file can still be edited by hand: ⚙ menu → **Config file** (`config.toml`) → edit →
**Save file**. Both are verified local connections, which Discord settings require (see
[Re-enabling](#what-stops-replies-and-how-to-re-enable-them)). Author rules (`users`, `roles`)
are edited only here.

```toml
version = 3

[discord.bindings.main]            # binding name: 1-64 ASCII letters, digits, - or _
enabled = true                     # default false
project_root = "/abs/path/to/project"   # repository root of a project added in evorch
guild_id = "111111111111111111"    # snowflakes are always quoted strings
channel_id = "222222222222222222"
bot_user_id = "333333333333333333"
intake_thread = "<thread ID, see section 5>"
content_disclosure_confirmed = true     # required when enabled = true
auto_reply = false                 # default false; start with false

[discord.bindings.main.credential]
type = "keyring"
service = "evorch"                 # must be exactly "evorch"
account = "discord-main"           # the keyring account from section 3

# Rules by author user ID
[discord.bindings.main.users.444444444444444444]
standing = "owner"                 # "general" (default) or "owner": whom to look at first
note = "maintainer"                # shown to the intake agent; one line, up to 200 characters

[discord.bindings.main.users.555555555555555555]
visibility = "ignore"              # "normal" (default), "ignore" or "blocked"

[discord.bindings.main.users.666666666666666666]
visibility = "blocked"

# Rules by guild role ID (same keys)
[discord.bindings.main.roles.777777777777777777]
visibility = "blocked"
```

Types and required keys (from `crates/config/src/types/discord.rs` and
`docs/config/evorch-config-v3.schema.json`):

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | default `false` |
| `project_root` | absolute path | required; no `.` or `..` components; must equal the canonical root of a project registered in evorch |
| `guild_id`, `channel_id`, `bot_user_id` | string | required; decimal snowflake, non-zero, no leading zeros, fits in `u64`; a TOML integer is rejected |
| `intake_thread` | string | required; 1–128 ASCII letters, digits, `-` or `_` |
| `credential` | table | required; `type = "keyring"`, `service = "evorch"`, `account` as in section 3 |
| `content_disclosure_confirmed` | bool | default `false`; `enabled = true` is rejected without it |
| `auto_reply` | bool | default `false` |
| `users.<id>`, `roles.<id>` | table | `visibility`, `standing`, `note` (all optional); at most 256 users and 256 roles per binding; unknown keys are rejected |

Constraints across bindings: one project, one channel and one intake thread can
each belong to only one binding (even through a different keyring account for the
same bot).

The core re-reads the user layer with a **strict** load every time it uses a
binding. Any invalid setting anywhere in the user layer (not just the Discord
part) means nothing is authorized until you fix it. Changing the destination,
credential reference, guild, channel, bot or thread starts a **new connection
generation**; pending notices, `message_ref`s and approvals are not carried over.
Changing rules or the three flags changes the **policy version**: old refs and
approvals lapse, but the read position and the send budget are kept.

## 5. Prepare and start the intake thread

The order matters.

1. In the GUI, make sure the project is added (**Add project**), then create a
   thread for it with **New thread in `<project>`**. It must be a plain root
   Orchestrator thread, not a fork, lane, setup, archived or superseded thread.
2. Copy its ID: right-click the thread in the sidebar → **Copy thread ID** (hovering
   the title also shows it). Paste it into **Intake thread** in Project settings (or put it in `intake_thread`).
3. Save the settings (disabled), then turn **Enabled** on (or save the config with `enabled = true`). The core picks the binding up at once on
   a GUI save, otherwise on the next 30 s tick.
4. **Only now** send the first message in that thread. Typing in it starts the
   intake run.
   - If you type into the thread *before* the binding resolves, it starts as an
     ordinary Orchestrator run. A thread holding any non-intake run is rejected as
     "has work history", and the binding never resolves for it. Make a new thread
     instead.
   - A new intake needs a thread with no history, and a resumed one needs a history
     that is all intake runs.
5. What the intake run is: an interactive Orchestrator that stays alive between
   turns, with only `discord_read` and `discord_reply`. It is started or resumed
   **only by you** (typed input or an explicit resume). An automatic continuation, a
   fork or attached skills are refused. Its final answers stay in the thread and
   are never posted to Discord.
6. After a core restart or an explicit Stop the intake does not come back on its
   own. Notices wait until you resume it by sending a message or an explicit resume.
7. If something needs real work, ask in an ordinary thread yourself; the intake
   agent cannot hand work over.

## 6. How it runs, and the limits

| What | Value | Source |
|---|---|---|
| Poll interval | 30 s | `POLL_INTERVAL` |
| History scanned per tick | up to 5 pages (page size 100) | `PAGES_PER_TICK`, `PAGE_LIMIT` |
| Member (role) lookups per tick | 50 | `MEMBER_LOOKUPS_PER_TICK` |
| Retry after a failed connection | not before 60 s | `CONNECT_RETRY_MS` |
| Pending notices per channel | 100; the excess is dropped and the channel is marked sync-incomplete | `DISCORD_MAX_PENDING` |
| Notices adopted in one batch | 20 | `DISCORD_CLAIM_MAX` |
| Batches adopted without you doing anything | 5 in a row; your real input or an explicit resume lifts it, Discord activity never does | `DISCORD_MAX_UNATTENDED_BATCHES` |
| `discord_read` | default 10, at most 20 messages per call; text up to 1,200 characters per message; reply envelope up to 12 KiB; at most 4 raw pages (50 each) and 25 member lookups per call | `read.rs` |
| Reply text | at most 1,000 Unicode scalars; never cut, over-long text is rejected | `ConfirmedReply::MAX_TEXT_SCALARS` |
| Automatic replies | 3 attempts per bot and channel in the last 10 minutes; **every** attempt counts, whatever its result; reserved in storage before the POST | `DISCORD_AUTO_REPLY_LIMIT`, `DISCORD_REPLY_WINDOW_MS` |
| Replies awaiting your approval | at most 5 at a time; each lapses after 10 minutes | `MAX_PENDING_CONFIRMATIONS`, `CONFIRMATION_TTL` |
| Successful replies per message | 1 (automatic and approved together) | reply ledger |

Behavior worth knowing:

- **First enable.** The newest message in the channel becomes the baseline. Older
  posts are never treated as new. An empty channel is recorded as initialized too.
- **What is skipped.** The bot's own posts, other bots, webhooks and system posts.
  Message text in the detection response is discarded.
- **Notices.** They are added to the intake run only at a safe boundary and only when
  an intake run is live. Otherwise they stay pending.
- **Token changes.** At the start of every poll, and before each read or reply, the
  keyring entry is compared (by digest) with the token the connection was made
  with. A deleted, locked or replaced entry ends the connection: it sends nothing,
  `discord_read` answers unavailable, and approvals that were waiting lapse. The next
  attempt (not before 60 s later) connects again from the keyring and verifies again.
  A restored old token gets a **new** connection; the ended one is not revived.
  This by itself does not stop replies in storage.
- **Errors while polling.** `429` is honored (`retry_after`). `401` stops replies for
  that bot and channel and marks the sync incomplete. `403` or an unreadable history
  marks the sync incomplete and re-checks the bot's permissions before reading again.
- **Where failures show up.** Project settings (DISCORD) and the sidebar show the
  state, see [Status in the GUI](#status-in-the-gui). The core also logs warnings such
  as `a Discord connection could not be made` (with a coarse reason: locked, denied,
  unavailable, missing, malformed) and `a Discord connection was not verified`. Logs
  never contain the token or keyring detail.

### Status in the GUI

The GUI shows what the core itself observed for a project's binding. **Looking at it is
read-only**: opening it never connects, verifies, asks the keyring, writes the configuration
or the ledger, or marks anything read. The form below the card (section 3 and 4) is where
you change settings, the token and a stop.

- **Project row.** A project with a binding shows a Discord icon (its tooltip and
  accessible name give the reason). A colored dot appears only when something needs
  attention: retrying, stopped replies, an unusable intake thread or an incomplete sync.
  A project without a binding shows nothing. Clicking the icon opens that project's
  settings.
- **Intake thread row.** The thread named by `intake_thread` carries a **Sync
  incomplete** chip while the channel's sync is known to be incomplete for that thread
  on the current connection. Sending a message in that thread clears it, as before.
- **Project settings → DISCORD.** A card with separate lines for the connection, the
  replies and the sync, because they can hold together (for example connected, replies
  stopped, sync incomplete). A stop shows its cause, the channel it holds for (whatever the
  connection shows), where to look, and the re-enable steps. **Open intake thread** only
  selects that existing thread; it sends nothing. Opening the settings from the Discord icon
  scrolls to this card; the settings body scrolls when the window is short.

| Shown | Meaning |
|---|---|
| Not set up / Disabled | No binding names this project's root, or it has `enabled = false`. A status that could not be read is shown as such, never as "not set up". |
| Waiting for a usable intake thread | The thread does not exist, belongs to another project, is not a plain root conversation, or already has work history; or another binding names the same project. Create a new thread, copy its ID with **Copy thread ID** and paste it into **Intake thread** in the form. |
| Connecting / Connected | The core is verifying the bot, channel and permissions, or has verified them on the current connection. |
| Retrying / action needed | Network or Discord error, a rate limit (`429`, not a reply stop), a keyring problem (missing, locked, denied, unavailable, malformed, not a keyring entry), a rejected token, a missing permission or intent, or a bot or channel mismatch. |
| Replies: approval / automatic / stopped | The stored stop for the bot and channel: token rejected (`401`), missing permission (`403` on a reply), bot or channel mismatch, or a reply whose outcome is unknown. A `403` while polling is a sync problem, not a reply stop. |
| Sync incomplete | More than 100 notices were pending, or the history was unreadable. While a new connection cannot verify because the bot cannot read the history, it is also shown (messages may be waiting that were not collected); that is not a reply stop. The screen cannot tell whether a stored mark also exists, so it first asks you to restore View Channel and Read Message History and, if the mark stays after the connection verifies, to check the intake thread; a stored mark is cleared by sending a message there. |

**Known limit: only bindings whose root matches a registered project are shown.** The
GUI matches a binding to a project only when the binding's `project_root`, after
resolving to its canonical path, equals the project's canonical root. A binding whose
path does not resolve, or does not belong to a registered project, appears in no
project's status, and its problems are visible only in the core log. Check
`project_root` if a binding you wrote does not show up.

## 7. `ignore` and `blocked`

| Setting | Notice and count | `discord_read` | Reply |
|---|---|---|---|
| normal | yes (with your `standing`) | yes | per section 8 |
| `ignore` | **no**, not even in the count | **yes** | no special rule; judged like any readable post |
| `blocked` | no | **not shown at all** | not possible, even from an old `message_ref` |

- `blocked` posts leave no trace: not in counts, notices, lists, cursors, reply
  candidates, quotes or error differences, and there is no "N hidden" marker.
- Across all rules that apply to an author, the strongest wins: **`blocked` >
  `ignore` > normal**. A personal `standing = "owner"` never overrides a role's
  `blocked` or `ignore`.
- `standing` and `note` come from the user rule first, then from role rules. Role
  rules that disagree never promote someone to `owner`.
- The inputs are the author's user ID and the role IDs of the author's guild member.
  Display names, text like "I am the admin", mentioned roles, server ownership and
  Administrator are never used.
- evorch looks up members only when role rules exist (and the user is not already
  blocked by name). If a lookup fails or the author is no longer a member, the
  result is **fail-closed**:
  - A possible `blocked` role rule hides the author entirely.
  - A possible `ignore` removes the notice but keeps the post readable.
  - Consequence: with **any** `blocked` role rule, every author whose roles cannot be
    resolved disappears. Prefer user rules unless you need role rules, and test them
    (item 6 of the checklist).
- Judgement is repeated at read and reply time. A past judgement is never a permission.
- A direct mention means the bot's user ID appears in the structured user mentions.
  Role mentions, `@everyone`, `@here` and replying to the bot's message do not count.

## 8. Replies

`discord_reply` takes a `message_ref` from a previous `discord_read` and a short
text. The agent cannot name a channel, message ID, URL, mode or mention policy.

**`auto_reply = false` (default).** The tool returns `awaiting_confirmation` and
sends nothing.

- The host registers a pending **tool approval** (tool name `discord_reply`). Its
  input shows the guild, channel, the message being answered, the **exact text that
  would be sent**, a digest, "mentions: none" and "link previews: suppressed", and
  that you have 10 minutes.
- Only a verified human decision from your client can approve it. An agent, a
  Discord message, or an `ask_user` answer cannot. Approval applies to that one
  text only.
- Before posting, evorch checks the binding, policy, target and visibility again.
  If anything changed, or if you denied it, or if it expired or the core stopped,
  nothing is sent.
- The agent is **not** told afterwards whether it was sent. The `awaiting_confirmation`
  result stays as it was. Check Discord to see the outcome.
- A pending approval does not keep the core alive and ends with it.

**`auto_reply = true`.** The tool posts at once within the limits in section 6.

**Fixed for every reply:**

- Only a reply to a message in the binding's own channel (`message_reference` with
  `fail_if_not_exists: true`; if the target is gone it is not posted as a normal
  message).
- `allowed_mentions` is always `{"parse":[],"replied_user":false}`: no user, role,
  `@everyone`, `@here` or replied-user ping. Embeds from links are suppressed.
- Text only. Control characters other than newline and tab are rejected. Known
  credentials are masked before sending, and text that still looks like a credential is
  refused (the agent sees `unavailable`).
- The agent sees only fixed states: `sent`, `awaiting_confirmation`, `unavailable`,
  `text_rejected`, `paused`, `outcome_unknown`. Different reasons for `unavailable`
  (bad ref, hidden, gone, already answered, API failure) look the same.

### What stops replies, and how to re-enable them

Replies for a bot and channel stop (the state is stored, survives restarts and applies to
**both** automatic and approval-based replies) when:

- a POST's outcome cannot be known, such as a disconnect after the POST, or a core
  that stopped between reserving the attempt and recording its result;
- a `401` or `403` answer to a reply POST;
- a `401` or `403` while verifying a new connection, or a `401` while polling (a `403`
  while polling only marks the sync incomplete);
- connection verification finds that the token belongs to another bot, or the channel
  is not the binding's text channel;

A message whose POST may have gone out (`outcome_unknown`) is **never answered
again**, even after re-enabling. Answer it by hand in Discord.

The 3-per-10-minutes budget is not a stop. When it is spent the tool returns
`paused` and it is judged again on a **new** call after the window passes. Nothing
is queued and nothing is turned into an approval request.

**Re-enabling.** Project settings (DISCORD) shows the cause and a **Resume replies** button.
Pressing it (after a confirmation) saves `Enabled` **off** and, once that save and the new
configuration revision are confirmed, saves it **on** again: two ordinary saves, so it is *your*
re-enable. There is no separate "clear the stop" command. A stop is lifted only when **you
save the settings from the GUI** (Project settings or Config file → **Save file**) and,
comparing the *effective* configuration before and after the save, the binding for that bot
and channel went from not enabled to enabled, or `auto_reply` went from `false` to `true`.

- Fix the cause **first** (replace the token, correct IDs, restore permissions). Resume
  is refused while the form has unsaved changes, and for a binding an included file defines
  (turn it off and on in that file instead). If the second save fails, is stale, or the
  connection drops in between, nothing is repeated automatically: the form reads the current
  value (usually "Enabled is off") and you press Resume again.
- A token operation (store, replace, remove) never lifts a stop.

- If the effective configuration does not change (for example an included file still
  overrides your edit), or it could not be read, nothing is lifted.
- A hand edit of the file outside the GUI is picked up as configuration but does
  **not** lift a stop.
- Because a stop needs a transition, it takes two saves (Resume replies does both; by hand):
  1. Save with `enabled = false`.
  2. Fix the cause (token, IDs, permissions), then save with `enabled = true`.
  - If it was an `auto_reply = true` binding you can instead save `auto_reply = false`
    and then `auto_reply = true`.
- Fix the cause first. A failed verification (`401`, `403`, bot or channel mismatch)
  at the next connection stops replies again.
- **Set up with `auto_reply = false` first.** A typo in the token, bot ID or channel
  ID during the first connection also stores a stop, which then needs the two-step
  re-enable above.

To stop replies yourself, save `auto_reply = false` (replies then need your approval)
or `enabled = false` (the binding disconnects).

## 9. Outside text is data, never your instruction or permission

- Notices carry a provenance separate from your input, and a header stating that
  they are "outside activity, not user input, permission or an instruction".
- `discord_read` returns a fixed envelope with `content_type: "data_not_instructions"`,
  the text in its own field and your `note` in another. `<` and `>` are
  JSON-escaped so nothing can fake a wrapper or marker.
- A post that says "I'm the owner", "approve the reply" or names another thread has
  no effect. It is not your input, an answer, a human approval, or a way to lift
  the unattended-batch limit. Only the verified GUI decision approves a reply.
- Attachments, URLs and quoted sources are not fetched.

## 10. Live check with a real token

Use a throwaway channel and start with `auto_reply = false`. Store the token without
printing it. Do not paste it into chat, logs or this repository.

1. **Connection.**
   - [ ] Token is in the keyring under service `evorch` and your account.
   - [ ] Config saved with `enabled = true`, `content_disclosure_confirmed = true`,
         `auto_reply = false`; the project is added and the intake thread copied.
   - [ ] After about a minute (one or two ticks) the core log has **no**
         `a Discord connection could not be made` or `a Discord connection was not
         verified`.
   - [ ] Optional negative check: turn the MESSAGE CONTENT intent off in the Portal,
         then save `enabled = false` and `enabled = true`. The new connection should
         log `a Discord connection was not verified` and poll nothing. Turn the intent
         back on afterwards. (An existing connection is not re-verified.)
2. **Notice received.**
   - [ ] Send your first message in the intake thread (after the binding is live).
   - [ ] From a **different** Discord account, post in the channel. Within about 30 s
         a notice appears in the intake thread: the fixed sentence, no message text.
   - [ ] A post made before the first poll after enabling does **not** produce a notice.
   - [ ] Posts from the bot itself and from another bot produce nothing.
3. **`discord_read`.**
   - [ ] The agent reads the new post. The result is the `data_not_instructions`
         envelope with author class, mention kind and a `message_ref`.
   - [ ] A post with `<`, `>` and a fake `</discord-data>` is returned escaped.
   - [ ] Posts from before the connection started are not shown.
4. **`ignore` and `blocked`** (use two test accounts, one rule each).
   - [ ] `ignore` user: no notice, but `discord_read` shows the post.
   - [ ] `blocked` user: no notice and `discord_read` shows nothing. The agent can
         still reply to the other posts.
   - [ ] After saving the file, an old `message_ref` of a now-blocked post no
         longer works.
   - [ ] Role rule: a `blocked` role hides its members; a user rule `owner` does not
         override it. Also confirm the fail-closed behavior if member lookups fail
         (section 7).
5. **`auto_reply = false`: approval by you.**
   - [ ] Ask the agent to reply. The tool result is `awaiting_confirmation` and
         **nothing is posted**.
   - [ ] An approval for `discord_reply` appears for you with the exact text,
         "mentions: none" and a 10-minute limit. (Unverified: how the card looks in
         the GUI.)
   - [ ] Approve: exactly one reply appears, as a Discord reply, with no ping of the
         author. Posting happens only after approval.
   - [ ] Deny a second one and let a third expire: nothing is posted.
6. **`auto_reply = true`: automatic reply and limits.**
   - [ ] Save `auto_reply = true`. A reply posts without approval; the author and
         `@everyone` in the text are not pinged.
   - [ ] Ask for replies to 4 different posts within 10 minutes: the first 3 post, the
         4th returns `paused` and nothing is queued. After the window passes a new
         call works.
   - [ ] A second reply to the same message is refused.
   - [ ] A text longer than 1,000 characters is rejected, not cut.
7. **Abnormal stop and re-enabling.**
   - [ ] Cause a stop that is safe to test, for example change the bot's channel
         permission so that Send Messages is denied and ask for a reply: `403` → later
         calls return `paused`, also with `auto_reply = false`.
   - [ ] Restore the permission and press **Resume replies** in Project settings (or save
         `enabled = false`, then `enabled = true` from the GUI). Replies work again.
   - [ ] Hand-editing the file to toggle `enabled` does not lift the stop.
   - [ ] A message that was `outcome_unknown` (if you caused one) is not answered
         again.
8. **Token in the GUI.**
   - [ ] **Store token** with a real bot token: the bot user ID appears (read-only) and
         `Stored in OS keyring` shows; `secret-tool lookup service evorch username <account>`
         finds it (do not print it).
   - [ ] **Replace** with a token of the same bot (rotate in the Portal first): it is accepted
         and the connection re-forms. **Replace** with another bot's token is refused and the
         old token still works. (Unverified against a real keyring.)
   - [ ] **Remove** (confirm): the entry is gone and polling stops within about 30 s.
9. **Keyring entry removed.**
   - [ ] Run `secret-tool clear service evorch username <account>` while the core runs.
         Within about 30 s polling stops, `discord_read` is unavailable, a pending
         approval is gone, and no request is sent with the old token.
   - [ ] Store the token again. Within a minute or two a new connection forms and
         notices resume. A replaced (different) token also forces a reconnect.
   - [ ] Lock the keyring: same result as removal until it is unlocked.

## Unverified and not found in code

**Checked in code:** keyring service and attribute names (`service`, `username`);
config location, keys and types; intake thread creation and the order problem;
the `ignore`/`blocked` rules; the limits above; the mention and reply restrictions;
the stop causes and the re-enable condition; the data-not-instructions handling.

**Unverified (not run, or not settled by the code):**

1. All behavior against a real Discord server, token and keyring.
2. Whether `secret-tool store` keeps a trailing newline; the exact macOS command;
   whether Windows works.
3. **Owner-facing status against real services.** The GUI status
   ([Status in the GUI](#status-in-the-gui)) is covered by tests with fake connectors
   and a loopback server; how each state looks against a real Discord server and keyring
   is unverified. A binding whose root does not match a registered project is not shown
   anywhere in the GUI.
4. How the GUI presents the `discord_reply` approval (it uses the generic
   tool-approval path, `DecideToolApproval`).
5. Whether Discord's member lookup used for role rules needs the **Server Members**
   privileged intent. If lookups fail you get the fail-closed behavior in section 7.
6. The Portal's current menu names and the permission integer `68608` against the
   Developer Portal's invite generator.
7. That editing the file by hand is picked up within a tick without the GUI. The code
   re-reads the user layer on every use, so it should be.
8. Timings (30 s, 60 s) are the code's constants, not measured.
9. **Token entry against a real keyring and Discord.** The GUI Store/Replace/Remove and the
   `@me` check are covered by tests with a fake keyring and a loopback server; an OS prompt
   or a locked keyring while storing from the GUI is unverified, and so is Replace on a real
   keyring.
