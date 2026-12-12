# Discord intake: setting up a real bot

This guide is for the person who runs evorch and wants a project to watch Discord
channels. It follows [ADR 0047](../intents/evorch/decisions/0047-project-discord-integration.md)
(Phase 1) and [ADR 0049](../intents/evorch/decisions/0049-project-discord-multi-source-intake.md)
(Phase 2). It is written for the owner who sets it up and for whoever operates the core.

**Verification status.** Every statement about evorch here was checked against the
code on `main`. Statements about Discord's own side (Developer Portal menus, the `bot`
invite scope, permission bits) come from Discord's documentation, not from the code.
**Nothing was run against a real Discord server, a real bot token or a real OS keyring.**
Where the code does not settle something, the text says **Unverified** and
[Unverified and not found in code](#unverified-and-not-found-in-code) collects those
points. Work through the [live check](#13-live-check-with-a-real-token) once and correct
this page where reality differs.

## What it does and does not do

- One project has **one Discord binding**: one bot, one dedicated evorch **intake
  thread**, and up to **8 guilds and 16 parent channels** (ordinary text channels)
  in total. Different channels of one guild may belong to different projects; one
  channel belongs to only one binding.
- A running core polls those channels over Discord's REST API every 30 seconds. There
  is no Gateway connection and no resident relay.
- New human posts become **body-less notices** ("New Discord activity" plus an opaque
  reference, your priority label and whether the bot was directly mentioned) in the
  intake thread. A notice never carries message text, a post author's name or a
  quote.
- The intake agent has six tools: `discord_read`, `discord_reply`, `discord_subscribe`,
  `discord_delete_message`, `discord_set_member_role` and `intake_propose_work`. It has
  no shell, files, web, MCP, skills or delegation.
- It can follow **public threads** of a registered channel
  ([section 9](#9-public-threads)), **delete one message** and **give or take away one
  role you chose** ([section 10](#10-moderation-the-bots-discord-permissions-are-the-gate)),
  and **offer a post to a conversation you chose** for project work
  ([section 11](#11-handing-posts-on)).
- Replies go out without asking you only where `auto_reply` (channel) or
  `thread_auto_reply` (followed threads) is on, which is the default for a new setup.
  Where it is off, you approve one reply at a time. What an author writes, claims or
  mentions never grants permission.
- Not supported: DMs, private threads, forum and media channels, attachments, embeds,
  editing messages, bulk delete, locking or archiving threads, creating or editing
  roles, timeouts, kicks and bans.
- Polling is not a reason to keep the core alive. While the core is stopped (or has
  exited because it was idle) nothing is received; the channels are caught up, within
  limits, the next time the core runs.
- A binding in the **Phase 1 form** (`guild_id` and `channel_id` in the binding itself)
  is not read as a Phase 2 one and not migrated. It stays closed: nothing connects or
  is sent for it, and the GUI says so. Set the project up again as in
  [section 4](#4-write-the-binding-in-configtoml) and turn it on.

## 1. Decide before you enable

Enabling the binding needs `content_disclosure_confirmed = true` **on every channel** you
register. That flag means you have checked the following (ADR 0047 §5):

- The channel is dedicated, and its participants have been told that an AI agent
  reads it.
- Text the intake reads through `discord_read` stays in the intake conversation and is
  sent to your model provider on later turns, **including any fallback provider**.
  Check the provider's retention and training terms and how you would handle a deletion
  request. evorch does not delete text it already sent, and blocking an author
  later does not rewrite the history already sent.
- **One intake reads every channel and guild of the binding.** Text read from one
  community can show up in a reply in another. Keep communities that must not see each
  other's content in separate projects.
- Replies sent without your approval are **not** reviewed by you one by one, and
  they are on by default for a new setup (`auto_reply`, `thread_auto_reply`). Do not
  write non-public information into the intake thread. Turn the switch off in a
  channel where you want to approve every reply.
- If you choose a conversation to hand posts on to (section 11), that conversation can
  open what the intake has read. It is not isolated from the intake's history.
- Turning on `discover_public_threads` for a channel is a separate decision: the agent is shown
  each new public thread's title and its creator's top role, can read an overview of it, and reads its
  messages once it follows the thread. Tell the people who post in those threads.

## 2. Discord Developer Portal

1. Create an application and add a Bot.
2. Under **Bot → Privileged Gateway Intents**, turn on **MESSAGE CONTENT INTENT**.
   - evorch does not open a Gateway connection, but without the intent Discord
     returns empty message text.
   - On connect evorch reads the application's flags and refuses to run unless the
     `GATEWAY_MESSAGE_CONTENT` or `GATEWAY_MESSAGE_CONTENT_LIMITED` bit
     (bits 18 and 19) is set.
3. Invite the bot to **each** guild with the `bot` scope. One bot serves every guild
   of the binding.
4. Give the bot these permissions, **limited to the registered channels** (a channel
   permission overwrite is fine). Required:
   - View Channel
   - Read Message History
   - Send Messages
   - The three as one integer are `68608` (`1<<10`, `1<<11`, `1<<16`). The View Channel
     and Read Message History bits come from the code; the Send Messages bit
     (`1<<11`) comes from Discord's documentation.

   Add only what you want the agent to be able to do (section 10 explains the gate):
   - **Send Messages in Threads** (`1<<38`): replies in followed threads.
   - **Manage Messages** (`1<<13`): `discord_delete_message`.
   - **Manage Roles** (`1<<28`): `discord_set_member_role`. The bot's highest role must
     also rank above the role you choose and above the people it changes.

   Mention Everyone is not needed. Do not grant Administrator.
5. Collect these IDs (Discord → Settings → Advanced → Developer Mode, then
   right-click → Copy ID):
   - guild (server) ID and channel ID of each registered channel
   - user IDs and role IDs you want to write rules for
   - the ID of the quarantine role, if you want one (section 10)

   The bot's own user ID is not typed: the core reads it from the token (section 3).

On every connection (not on every poll), evorch calls Discord, **for each channel**, to
verify that:

- the token belongs to a bot and its user ID equals the binding's `bot_user_id`;
- the channel is a plain guild text channel (type 0) of its guild;
- the MESSAGE CONTENT flag is set;
- from the guild roles, the bot's roles and the channel's overwrites, the bot can
  View Channel and Read Message History.

**Send Messages is not checked** when connecting. A missing permission shows up as a
`403` on the first reply, which stops replies (see [Stops](#what-stops-writes-and-how-to-lift-them)).

## 3. Put the bot token in the OS keyring

Enter the token in **Project settings → DISCORD → BOT TOKEN** (the GUI is the usual way).
It is stored **only in the OS keyring**; evorch never writes it to a file, the
configuration, the database, an event or a log, and the field is cleared as soon as
it is sent. You can still store it yourself with your OS's credential tool (below),
for example when the GUI is not available.

**In the GUI.** The token field is write-only and its value is never shown again.

1. Paste the **bare token** and press **Store**. Before anything is written
   the core asks Discord who the token belongs to (`GET /users/@me`, over HTTPS, no
   redirects) and refuses a token that is not a bot's, is rejected (`401`), or when
   Discord cannot be asked (rate limit, network). A refused token changes nothing.
2. The bot's user ID shown in the form is **read from that answer** (when you save
   the settings); you never type it, and the field is read-only.
3. **Replace** stores a new token for the same bot (for example after rotating it in
   the Portal). A token of a **different** bot is refused and the stored one is kept:
   to change the bot, edit `bot_user_id` and the credential in the Config file.
   **Remove token** asks for confirmation and deletes the keyring entry.
4. Storing a token does not create a binding and does not connect. Save the settings
   (disabled first), then turn **Enabled** on. A token operation never lifts a stop.
5. The account (keyring entry) is named by the core for a new binding
   (`discord-<id>` derived from the project root). An existing hand-written binding
   keeps its own account.
   **Store, Replace and Remove overwrite or delete whatever is under the account, whoever put
   it there.** The old value is never read, shown, logged or sent anywhere; the only thing
   the GUI protects is that a previous token is not displayed. **Check again** only asks
   whether a token is there.
   If another binding or a provider uses the same keyring account, the form lists them
   and asks first (**Store for all**, or the Remove confirmation); the change then applies
   to all of them. If that list changes meanwhile, the operation stops and nothing is changed.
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

**The GUI way:** Project settings → **DISCORD**. **Set up** opens the form:

- **INTAKE THREAD**: pick one of the project's threads, or paste its ID (section 5).
- **HAND OFF TO**: the conversation that is offered posts (section 11), or **Off**.
- **GUILDS** and, inside each, **CHANNELS**: the guild ID, the optional quarantine role,
  and per channel the channel ID, the disclosure consent, **Reply automatically in
  this channel**, **Find new public threads** and **Reply automatically in subscribed
  threads**. The form stops adding at 8 guilds and 16 channels.
- **Save Discord settings** writes only those keys of the main `config.toml`. Author
  rules (users and roles), comments, other bindings and unrelated settings are not
  rewritten; the form shows only how many author rules exist and links to the Config
  file. A new binding is saved with `enabled = false`; its name (`p-<id>`) and
  `project_root` (the project's canonical root) are chosen by the core. A new
  setup shows both reply switches **on** and the thread discovery **off**. Changing a
  saved channel's setting starts a new connection for that channel only; the other
  channels keep their read position, pending notices and send budget.
- **Enabled** is a separate switch with its own save, and turning it on needs the
  consent on every channel.

The same file can still be edited by hand: ⚙ menu → **Config file** (`config.toml`) → edit →
**Save file**. Both are verified local connections, which Discord settings require (see
[Lifting a stop](#what-stops-writes-and-how-to-lift-them)). Author rules (`users`, `roles`)
are edited only here.

```toml
version = 3

[discord.bindings.main]            # binding name: 1-64 ASCII letters, digits, - or _
enabled = true                     # default false
project_root = "/abs/path/to/project"   # repository root of a project added in evorch
intake_thread = "<thread ID, see section 5>"
lead_thread = "<thread ID>"        # optional: the hand-off conversation (section 11); omitted = off
bot_user_id = "333333333333333333" # snowflakes are always quoted strings

[discord.bindings.main.credential]
type = "keyring"
service = "evorch"                 # must be exactly "evorch"
account = "discord-main"           # the keyring account from section 3

# Rules by author user ID (all guilds of the binding)
[discord.bindings.main.users.444444444444444444]
standing = "owner"                 # "general" (default) or "owner": whom to look at first
note = "maintainer"                # shown to the intake agent; one line, up to 200 characters

[discord.bindings.main.users.555555555555555555]
visibility = "ignore"              # "normal" (default), "ignore" or "blocked"

[discord.bindings.main.users.666666666666666666]
visibility = "blocked"

# One guild
[discord.bindings.main.guilds.111111111111111111]
quarantine_role_id = "888888888888888888"   # optional; the one role the agent may give and take away

# Rules by role ID of this guild (same keys as users)
[discord.bindings.main.guilds.111111111111111111.roles.777777777777777777]
visibility = "blocked"

# One registered parent channel of the guild
[discord.bindings.main.guilds.111111111111111111.channels.222222222222222222]
content_disclosure_confirmed = true   # required when enabled = true; default false
auto_reply = true                     # default TRUE; false = every reply waits for you
discover_public_threads = false       # default false
thread_auto_reply = true              # default TRUE; applies to followed threads only
```

**Defaults when a key is missing:** `auto_reply` and `thread_auto_reply` are **on**,
`discover_public_threads` and `content_disclosure_confirmed` are **off**. Write
`auto_reply = false` yourself where you want approvals; an explicit `false` is kept when the form
saves.

Types and required keys (from `crates/config/src/types/discord.rs`,
`crates/config/src/types/discord_file.rs` and `docs/config/evorch-config-v3.schema.json`):

| Key | Type | Notes |
|---|---|---|
| `enabled` | bool | default `false` |
| `project_root` | absolute path | required; no `.` or `..` components; must equal the canonical root of a project registered in evorch |
| `intake_thread` | string | required; 1–128 ASCII letters, digits, `-` or `_` |
| `lead_thread` | string | optional; another evorch thread than the intake thread, same character rule. It must be an ordinary conversation of the same project at delivery time (section 11) |
| `bot_user_id` | string | required; decimal snowflake, non-zero, no leading zeros, fits in `u64`; a TOML integer is rejected. The GUI fills it from the token |
| `credential` | table | required; `type = "keyring"`, `service = "evorch"`, `account` as in section 3 |
| `users.<id>` | table | `visibility`, `standing`, `note` (all optional); at most 256 per binding; unknown keys are rejected |
| `guilds.<id>` | table | 1 to 8 per binding; each needs at least one channel; `quarantine_role_id` (optional), `roles.<id>` (same keys as users, at most 256 per binding), `channels.<id>` |
| `guilds.<id>.channels.<id>` | table | 16 per binding in total; `content_disclosure_confirmed`, `auto_reply`, `discover_public_threads`, `thread_auto_reply` |

Constraints across bindings: one project can have one binding, and one channel and one
intake thread can each belong to only one binding (even through a different keyring account
for the same bot). A binding over the limits makes the whole user configuration invalid.

The core re-reads the user layer with a **strict** load every time it uses a
binding. Any invalid setting anywhere in the user layer (not just the Discord
part) means nothing is authorized until you fix it. Changing what identifies a connection
(guild, channel, bot, credential reference, intake thread) starts a **new connection generation**
for the channels it affects; pending notices, `message_ref`s and approvals
are not carried over. Changing rules, the quarantine role or the switches changes the
**policy version**: old refs and approvals lapse, but the read position and the send budget
are kept.

## 5. Prepare and start the intake thread

The order matters.

1. In the GUI, make sure the project is added (**Add project**), then create a
   thread for it with **New thread in `<project>`**. It must be a plain root
   Orchestrator thread, not a fork, lane, setup, archived or superseded thread.
2. Choose it in **Intake thread** in Project settings (or paste its ID; right-click the thread
   in the sidebar → **Copy thread ID**; or put it in `intake_thread`).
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
   turns, with only the six Discord tools. It is started or resumed
   **only by you** (typed input or an explicit resume). An automatic continuation, a
   fork or attached skills are refused. Its final answers stay in the thread and
   are never posted to Discord.
6. After a core restart or an explicit Stop the intake does not come back on its
   own. Notices wait until you resume it by sending a message or an explicit resume.
7. The intake cannot do project work itself. To get work done from a post, either
   ask in an ordinary thread yourself or set up the hand-off in section 11.

## 6. How it runs, and the limits

| What | Value | Source |
|---|---|---|
| Poll interval | 30 s | `POLL_INTERVAL` |
| History scanned per tick | up to 5 pages (page size 100) per channel, 12 pages for the whole core | `PAGES_PER_TICK`, `PAGES_PER_TICK_ALL` |
| Member (role) lookups per tick | 100 per channel and 100 for the whole core | `MEMBER_LOOKUPS_PER_TICK*` |
| Retry after a failed connection | not before 60 s | `CONNECT_RETRY_MS` |
| Pending notices per channel | 100; the excess is dropped and the channel is marked sync-incomplete | `DISCORD_MAX_PENDING` |
| Notices adopted in one batch | 20 for the whole intake | `DISCORD_CLAIM_MAX` |
| Batches adopted without you doing anything | 5 in a row per intake; your real input or an explicit resume lifts it, Discord activity never does | `DISCORD_MAX_UNATTENDED_BATCHES` |
| Thread discovery | 40 requests per channel per tick, 80 for the whole core; 10 new threads per channel per tick | `threads.rs` |
| Followed threads | up to 25 per channel; 2 pages per thread per tick | `DISCORD_MAX_SUBSCRIBED_THREADS`, `THREAD_PAGES_PER_TICK` |
| `discord_read` | default 10, at most 20 messages per call; text up to 1,200 characters per message; reply up to 12 KiB; at most 4 raw pages (50 each) and 25 member lookups per call. A thread call: at most 150 requests and 50 lookups | `read.rs`, `threads.rs` |
| Thread overview | the opening post, up to 200 characters | `OVERVIEW_SCALARS` |
| Reply text | at most 1,000 Unicode scalars; never cut, over-long text is rejected | `ConfirmedReply::MAX_TEXT_SCALARS` |
| Automatic replies | 3 attempts per bot and channel in the last 10 minutes, its threads counted together; **every** attempt counts, whatever its result; reserved in storage before the POST | `DISCORD_AUTO_REPLY_LIMIT`, `DISCORD_REPLY_WINDOW_MS` |
| Message deletions | 1 attempt per bot and channel per 60 s, its threads counted together | `DISCORD_DELETE_WINDOW_MS` |
| Role changes | 1 attempt per bot and guild per 60 s, give and take away together | `DISCORD_ROLE_WINDOW_MS` |
| Replies awaiting your approval | at most 5 at a time; each lapses after 10 minutes | `MAX_PENDING_CONFIRMATIONS`, `CONFIRMATION_TTL` |
| Successful replies per message | 1 (automatic and approved together) | reply ledger |
| Posts waiting for the hand-off conversation | 5 pending; 5 offered without your input; one at a time | `DISCORD_CANDIDATE_*` |

Behavior worth knowing:

- **First enable.** The newest message of each channel becomes the baseline. Older
  posts are never treated as new. An empty channel is recorded as initialized too.
  A channel you add later gets its own baseline; the others are unaffected.
- **What is skipped.** The bot's own posts, other bots, webhooks and system posts.
  Message text in the detection response is discarded.
- **Notices.** They are added to the intake run only at a safe boundary and only when
  an intake run is live. Otherwise they stay pending.
- **Token changes.** At the start of every poll, and before each read or write, the
  keyring entry is compared (by digest) with the token the connection was made
  with. A deleted, locked or replaced entry ends the connection: it sends nothing,
  `discord_read` answers unavailable, and approvals that were waiting lapse. The next
  attempt (not before 60 s later) connects again from the keyring and verifies again.
  A restored old token gets a **new** connection; the ended one is not revived.
  This by itself does not stop writes in storage.
- **Errors while polling.** `429` is honored (`retry_after`), and is shared by every channel of the
  same bot. `401` stops replies for that bot and marks the sync incomplete. `403` or an unreadable
  history marks the sync incomplete and re-checks the bot's permissions before reading again.
- **Where failures show up.** The Discord pane and the sidebar show the state, see
  [Reading the GUI](#reading-the-gui). The core also logs warnings such as `a Discord
  connection could not be made` (with a coarse reason: locked, denied, unavailable,
  missing, malformed) and `a Discord connection was not verified`. Logs never contain the
  token, keyring detail or any Discord name.

### Reading the GUI

The GUI shows what the core itself observed. **Looking at it is read-only**: opening it never
connects, verifies, asks the keyring, writes the configuration or the ledger, resumes a
conversation or marks anything read. The form (sections 3 and 4) is where you change settings and
the token; the **Resume** button of a stop (below) is the one thing in the pane that writes.

- **Project row.** A project with a binding shows a Discord icon (its tooltip gives
  `Discord · N/M OK`, stopped and sync information). A colored dot appears only when something needs
  attention. A project without a binding shows nothing. Clicking the icon opens the project's
  **Discord pane**; its gear opens the project's settings.
- **Thread rows.** The intake thread and the hand-off conversation each show a count of the posts
  waiting on them; pressing it opens the Discord pane. The intake thread also carries a **Sync
  incomplete** chip while a channel's sync is incomplete on the current connection; sending a message
  in that thread clears it.
- **Names.** Guilds, channels, threads and authors are shown by name, never by ID. A name the core has
  not seen yet is shown as unknown. Names are kept only in the core's memory, shown only in the GUI (this pane, the settings
  form and the destination of an approval), and gone when the core stops; they are never in a notice, a
  `discord_read` result, a log or the database. A thread or author you block is not named. (The
  conversation names in the rows below are your own conversations' titles, not Discord names.)
- **Discord pane.** In order:
  - **Hand off to**: the conversation chosen, or Off.
  - A headline `N / M channels OK`, then one row per channel with its guild, its state and icons for
    the reply mode (automatic, approval), stopped writes and incomplete sync.
  - **STOPPED**: one card per stopped write (Replies, Deletes, Role changes) with its cause, the
    places it holds for, what to check, and a **Resume** button.
  - **SYNC**: channels whose sync is incomplete, with **Open intake**.
  - **WAITING** (a count): posts that wait for the hand-off conversation or for the intake, and why:
    *Waiting for you*, *Conversation stopped*, *Conversation archived* or *Can't confirm conversation
    history* (the last two offer **Choose another**), *Intake stopped*. **Open** only selects that
    thread; nothing resumes until you send or resume there.
  - **POSTS** (a count): the posts handed on or answered, as `guild › channel › thread`, with the
    author's name, a chip for the reply on Discord (*Needs approval*, *Sent*, *Unknown*) and a chip for
    what the conversation reported (*Waiting*, *In progress*, *Declined*, *Done*). A post is listed
    and counted only while the core has lately confirmed it is visible under the current rules; a post
    whose author you now block disappears, name included. The core looks again at no more than 4 posts
    per channel per 30-second tick: first those it listed whose last confirmation is 5 minutes old or
    more, then, with the rest, posts it has no confirmation of (for example after a restart), going
    round waiting posts and answered posts three to one. A post that cannot be shown does not keep the
    others from being looked at; until it is confirmed it is neither listed nor counted.
- **In the conversation a post was handed to** two rows stand in the transcript, for the owner's screen
  only (nothing of them reaches an agent, and neither is your message or an approval):
  - **Discord post** stands where the conversation was told of a candidate. It shows where the post
    came from (`guild › channel › thread`) and the author's name, never what the post says and no ID. A
    button selects the intake thread (it sends nothing). The history carries the notice because the
    core's ledger confirms that this conversation took that candidate; your own message with the same
    words is only your message. The row appears only when the project's Discord status lists that post
    as handed to **this** conversation (so not before the intake has answered it); a notice the screen
    cannot place (the post is gone, its author is blocked, it went to an earlier conversation) is not
    shown at all, because what it says is for the conversation's agent.
  - **Reported to Discord intake** appears where the conversation recorded a result with `send`
    (`kind=reply` to the candidate) and the call was answered `recorded`. It shows *In progress*
    (`accepted`), *Declined* or *Done* (`completed`). Nothing is sent to Discord by it.
- **In the intake thread** two rows stand in the transcript, again for the owner's screen only and
  never carrying an ID or what a post says:
  - **Reported by** appears where the conversation a post was handed to reported on it: the
    conversation's name and *In progress*, *Declined* or *Done*, with the tooltip "Reported by …
    Not your instruction.". It appears as soon as the report is delivered, with or without a reply
    of the intake. It is built from what the core recorded (the delivery receipt, the ledger and the
    conversation's title, all kept across restarts) and shown as a notice of the history. It replaces
    nothing you typed: your own message with the same words stays a message. The name is that of the
    conversation that reported, even if you chose another one later, and the row stays when the post's
    author is blocked afterwards. Where the core cannot tie the receipt to a ledger entry or a
    conversation, no row is shown.
  - **Handed off to** replaces the intake's `intake_propose_work` call with a row naming the
    conversation, the post's place and author and what it reported. It is shown only for a post the
    project's Discord status lists as handed to the conversation chosen **now**, which is the case
    once the intake has answered it (the status lists a post only with a reply). Until then, and for
    any post handed to an earlier conversation, the call stays in its group of tool calls.

| Channel row | Meaning |
|---|---|
| Not set up / Disabled | No binding names this project's root, or it has `enabled = false`. A status that could not be read is shown as such, never as "not set up". |
| Waiting for a usable intake thread | The thread does not exist, belongs to another project, is not a plain root conversation, or already has work history; or another binding names the same project. Create a new thread and choose it in **Intake thread**. |
| Connecting / Connected | The core is verifying the bot, channel and permissions, or has verified them on the current connection. |
| Retrying / action needed | Network or Discord error, a rate limit (`429`, not a stop), a keyring problem (missing, locked, denied, unavailable, malformed, not a keyring entry), a rejected token, a missing permission or intent, or a bot or channel mismatch. |
| Sync incomplete | More than 100 notices were pending, or the history was unreadable. While a new connection cannot verify because the bot cannot read the history, it is also shown. Restore View Channel and Read Message History and, if the mark stays after the connection verifies, check the intake thread; a stored mark is cleared by sending a message there. |
| Closed | The binding is in the Phase 1 form. Set the project up again in the form. |

**Known limit: only bindings whose root matches a registered project are shown.** A binding
whose `project_root`, after resolving to its canonical path, does not equal a registered project's
canonical root appears in no project's status, and its problems are visible only in the core log.

## 7. `ignore` and `blocked`

| Setting | Notice and count | `discord_read` | Reply, delete, role change |
|---|---|---|---|
| normal | yes (with your `standing`) | yes | per sections 8, 10 |
| `ignore` | **no**, not even in the count | **yes** | no special rule; judged like any readable post |
| `blocked` | no | **not shown at all** | not possible, even from an old `message_ref` |

- `blocked` posts leave no trace: not in counts, notices, lists, cursors, reply
  candidates, quotes or error differences, and there is no "N hidden" marker. This also holds for
  the GUI: a blocked author or thread is never named or listed.
- Across all rules that apply to an author, the strongest wins: **`blocked` >
  `ignore` > normal**. The rules of **every** role the author holds count, not only the top one. A
  personal `standing = "owner"` never overrides a role's `blocked` or `ignore`.
- **What the agent sees of an author** is the user ID and **one role: the highest the author holds**
  in that guild, ordered as Discord orders them (`@everyone` is lowest; the same position falls back
  to the older ID). Lower roles are not listed. Your `standing` and `note` come from the user rule
  first, then from role rules, as a field apart from Discord's role name. Role rules that disagree never
  promote someone to `owner`.
- The **quarantine role** of a guild (section 10) counts as an `ignore` rule for that binding without a
  `roles` entry. An explicit `blocked` on the same role stays `blocked`.
- The inputs are the author's user ID and the role IDs of the author's guild member.
  Display names, text like "I am the admin", mentioned roles, server ownership and
  Administrator are never used.
- evorch looks up members only when role rules exist (and the user is not already
  blocked by name). If a lookup fails or the author is no longer a member, the
  result is **fail-closed**:
  - A possible `blocked` role rule hides the author entirely.
  - A possible `ignore` removes the notice but keeps the post readable.
  - Consequence: with **any** `blocked` role rule, every author whose roles cannot be
    resolved disappears. Prefer user rules unless you need role rules, and test them.
- Judgement is repeated at read, reply, delete and role-change time. A past judgement is never a
  permission.
- A direct mention means the bot's user ID appears in the structured user mentions.
  Role mentions, `@everyone`, `@here` and replying to the bot's message do not count.

## 8. Replies

`discord_reply` takes a `message_ref` from a previous `discord_read` and a short
text. The agent cannot name a channel, message ID, URL, mode or mention policy.

**Where the switch is on** (`auto_reply` for the channel, `thread_auto_reply` for its
followed threads) the tool posts at once within the limits in section 6.

**Where it is off** the tool returns `awaiting_confirmation` and sends nothing.

- The host registers a pending **tool approval** (tool name `discord_reply`). Its
  input shows the guild, channel and thread **by name** (no IDs), the message being answered, the
  **exact text that would be sent**, a digest, "mentions: none" and "link previews: suppressed",
  and that you have 10 minutes. What you approve is bound to the real IDs, not to the names.
  When the post being answered was handed on to the conversation chosen now, the input also names
  that conversation and what it reported (`handed_off`), and the card shows it as one line, **Handed
  off to** *name* *state*, between the tool name and the input (the input of this approval is read as
  soon as the card is up). The core adds it only when its ledger ties the reply to that post, in the
  same guild, channel, thread and subscription as the confirmed reply, and to the conversation chosen
  now; otherwise the line is left out. It changes neither the text, the digest, the approval nor
  what the agent is told.
- Only a verified human decision from your client can approve it. An agent, a
  Discord message, or an `ask_user` answer cannot. Approval applies to that one
  text only.
- Before posting, evorch checks the binding, policy, target and visibility again.
  If anything changed, or if you denied it, or if it expired or the core stopped,
  nothing is sent.
- The agent is **not** told afterwards whether it was sent. The `awaiting_confirmation`
  result stays as it was. The POSTS list shows *Needs approval* / *Sent* / *Unknown*.
- A pending approval does not keep the core alive and ends with it.
- A card appears **only** when everything else allows the reply. A thread that is not followed, a
  blocked post, a spent budget or a stop is never turned into a card.

**Fixed for every reply:**

- Only a reply to the message the agent read, in **that** channel or thread (`message_reference` with
  `fail_if_not_exists: true`; no fallback to the parent, and never a plain post).
  A thread must be followed, and an archived thread gets no reply (evorch does not unarchive).
  The bot needs Send Messages in the channel, and Send Messages in Threads in a thread.
- `allowed_mentions` is always `{"parse":[],"replied_user":false}`: no user, role,
  `@everyone`, `@here` or replied-user ping. Embeds from links are suppressed.
- Text only. Control characters other than newline and tab are rejected. Known
  credentials are masked before sending, and text that still looks like a credential is
  refused (the agent sees `unavailable`).
- The agent sees only fixed states: `sent`, `awaiting_confirmation`, `unavailable`,
  `text_rejected`, `paused`, `outcome_unknown`. Different reasons for `unavailable`
  (bad ref, hidden, gone, already answered, API failure) look the same.

### What stops writes, and how to lift them

Three kinds of write have a stop of their own, stored and kept across restarts:

| Write | Held for | Stops when |
|---|---|---|
| Replies | a bot and a channel (its threads included; both automatic and approval-based) | an outcome cannot be known (a disconnect after the POST, a core that stopped after reserving the attempt); a `401` or `403` to a reply POST; a `401` or `403` verifying a connection, or a `401` while polling; the token belongs to another bot or the channel is not the binding's |
| Deletes | a bot and a parent channel (threads included) | an outcome cannot be known; a `401` or `403` to the DELETE |
| Role changes | a bot and a guild | an outcome cannot be known; a `401` or `403` to the role request |

- A `403` to a **reply in a thread** stops only that thread, not the channel or other threads.
- A message whose POST may have gone out is **never answered again**; a delete or a role change of
  unknown outcome is **never repeated or reverted**. Check Discord and act by hand.
- The budgets (3 replies per 10 minutes, 1 delete or role change per 60 seconds) are not stops. When
  spent, the tool returns `paused` and a **new** call is judged again after the window. Nothing is queued
  and nothing is turned into an approval.

**Lifting a stop.** Fix the cause first (replace the token, correct IDs, restore permissions). Then in
the Discord pane press **Resume** on the stop's card and confirm. That lifts that one stop and writes no
configuration. A token operation never lifts a stop, and neither does a hand edit of the file.
For replies, saving from the GUI (Project settings, or Config file → **Save file**) also lifts the stop
when, comparing the *effective* configuration before and after, the channel went from not enabled to
enabled or `auto_reply` went from `false` to `true`. A failed verification (`401`, `403`, bot or channel
mismatch) at the next connection stops replies again.

**Set up with a reply switch off first** if you can: a typo in the token, bot ID or channel
ID during the first connection also stores a stop, which then needs the steps above.

To stop writes yourself, turn the reply switches off (replies then need your approval), take the bot's
permission away in Discord (deletes and role changes follow the bot's permissions), or save
`enabled = false` (the binding disconnects).

## 9. Public threads

Turn on **Find new public threads** (`discover_public_threads`) for a channel to let the intake learn of its
public threads. It is off by default. Private threads, forum and media channels are never read.

- **Announcement.** A thread created after discovery began is announced once, as a notice with the
  thread's cleaned title and its creator's highest role. There is no message text and no message
  count. Threads that existed when you enabled it, or were created between two ticks and archived,
  are not announced, and no thread list exists, so they cannot be followed.
- **Looking.** `discord_read` with the thread reference shows the opening post, up to 200 characters
  (`overview`), or the messages of a thread. Reading follows nothing and sends nothing.
- **Following.** `discord_subscribe` records in evorch that the intake wants the thread. The bot joins
  nothing on Discord. Only after following do the thread's new messages reach the intake (from the
  latest message on), and only then can it reply (per `thread_auto_reply`), delete there, or hand a
  post on. Following can be undone; up to 25 threads per channel at a time. After unfollowing (and following again), an
  earlier reference to write with does not work again.
- **blocked.** A thread whose creator or opening post comes from a blocked author is not announced, titled
  or offered. Posts inside a thread are judged one by one.
- Archived threads are not unarchived by evorch; replies there are refused, deletions still work.

## 10. Moderation: the bot's Discord permissions are the gate

The intake can delete one message and give or take away one role. **evorch asks nobody for these
and has no switch for them: Discord permissions of the bot decide.** A bot without Manage Messages cannot delete;
a bot without Manage Roles, or without a quarantine role set, cannot change a role. If you do not want the
agent to do it, do not give the bot the permission (or do not set a quarantine role).

**Delete a message** (`discord_delete_message`)

- The target is a person's message the agent read, in a registered channel or a followed thread,
  and visible under your rules (`ignore` can be deleted, `blocked` cannot be named at all).
- Right before the call the core checks again that the bot holds **Manage Messages in that
  channel, overwrites included**, and the other conditions of section 7.
- At most 1 attempt per 60 seconds per bot and channel, its threads together. The attempt is reserved before
  the DELETE is sent.

**Give or take away the quarantine role** (`discord_set_member_role`)

- You choose **one role per guild** (`quarantine_role_id`), in the form by name or by typing its role ID
  (`@everyone` and bot-managed roles are not offered). The agent cannot name any role, member or
  guild: it names a message it read and `assigned: true` or `false`, and the target is that
  message's author.
- Holders of the role are treated as `ignore` in this binding: their posts stop producing notices,
  including threads they start. This begins when a grant is reserved, and posts made during the quarantine
  stay silent after it ends.
- The bot must hold Manage Roles, its highest role must rank strictly above the chosen role, and
  the person must be a human who ranks below the bot, who is not the guild owner and not an administrator
  through any role **other than the chosen one**. Who gave the role does not matter, and the person's other
  roles are never rewritten.
- At most 1 attempt per 60 seconds per bot and guild, give and take away together, shared by every
  project that uses the same bot.
- **The warning icon.** A role carrying any of Administrator, Kick Members, Ban Members, Manage Channels,
  Manage Server, Manage Roles or Manage Webhooks shows a warning mark in the picker. It is **only
  display**: it blocks no save and no call, and what the role grants a member on Discord is your choice.
  A guild another project's binding also uses shows a shared mark, because a role change applies to the
  whole guild.
- Not a mute: evorch only stops noticing the person's posts. The role's Discord effects are whatever you
  set on the role.

Answers: delete `deleted` / `unavailable` / `paused` / `outcome_unknown`; role change `assigned` /
`removed` / `unchanged` / `unavailable` / `paused` / `outcome_unknown`. Different reasons for `unavailable`
look alike. Stops are described in section 8.

## 11. Handing posts on

By default the intake only reads and answers. **HAND OFF TO** (`lead_thread`) lets it offer a post
to one of your ordinary conversations for project work. It is **off** until you choose one.

- **What can be chosen.** A conversation of the same project that you started yourself: not
  archived, not a lane, branch, setup or worker thread, not an intake. It is checked again at every
  delivery. Nothing is inferred from the open tab, repository settings or Discord text.
- **Offer.** The intake calls `intake_propose_work` for **one post it has read**; it cannot say why, to whom or
  what to do. The host checks the post again (rules, place, quarantine) and, if it is still visible and
  `normal`, queues it. `ignore`, `blocked`, unverifiable posts and false references all answer
  `unavailable`; a full queue answers `paused`.
- **Delivery.** The conversation gets a body-less notice ("Discord 作業候補あり", marked as outside
  activity and not your request) that points at the intake's saved read. It reads the post there, so
  **it can also see the other posts on the same read page; this is not isolation** from the
  intake's history. It decides: ignore the post, treat it within your existing requests, or ask you. Work
  and lanes start only within what you asked. A post is never your instruction or approval.
- **Report back.** The conversation that took the post records `accepted`, `declined` or `completed`
  for it (a `send` reply to the candidate). That only records a state; nothing is posted to Discord, and
  `completed` means "that conversation says it is done", not that something was merged or released (the intake's history shows it as a **Reported by** row, see
  section 6). The intake
  gets a body-less notice ("Discord 作業状態あり") that is the conversation's work state, not your input. After
  `declined` or `completed` it may read that one post again and answer it **once**, in its own words and through the
  normal reply gate of section 8; it is told to hold back replies until then.
- **Limits.** 5 candidates pending and 5 offered without your input between your own messages for
  the whole project, one per delivery. Reports to the intake use the intake's own batch limits (20 per
  batch, 5 unattended batches, shared with ordinary notices). Reporting does not count as your input.
- **Waiting.** A stopped, archived or not yet started conversation is not woken. Waiting posts and
  unreported results have no time limit (they end only when retired, see the end of this page). After a core restart
  the posts wait until you send or resume in the chosen conversation; resuming only the intake does not
  wake it. The pane's WAITING lists them and why. Changing the conversation does not move posts that
  already wait; **Choose another** is offered when the old one can no longer take them.
- A conversation whose history cannot be confirmed as its own is skipped without waking anyone.

## 12. Outside text is data, never your instruction or permission

- Notices carry a provenance separate from your input, and a header stating that
  they are "outside activity, not user input, permission or an instruction".
- `discord_read` returns a fixed envelope with `content_type: "data_not_instructions"`,
  the text in its own field and your `note` in another. `<` and `>` are
  JSON-escaped so nothing can fake a wrapper or marker. Thread titles and role names are
  cleaned and escaped the same way.
- A post that says "I'm the owner", "approve the reply" or names another thread has
  no effect. It is not your input, an answer, a human approval, or a way to lift
  the unattended-batch limit. Only the verified GUI decision approves a reply.
- Attachments, URLs and quoted sources are not fetched.

## 13. Live check with a real token

Use a throwaway guild and channel and start with `auto_reply = false` and
`thread_auto_reply = false`. Store the token without printing it. Do not paste it into chat,
logs or this repository.

1. **Connection.**
   - [ ] Token is in the keyring under service `evorch` and your account.
   - [ ] Settings saved and **Enabled** on with the consent; the project is added and the intake
         thread chosen. The pane shows `N / N channels OK` after a minute, and the core log has
         **no** `a Discord connection could not be made` or `a Discord connection was not verified`.
   - [ ] With two guilds or channels: each shows its own row; adding a third later does not
         disturb the others' state.
   - [ ] Optional negative check: turn the MESSAGE CONTENT intent off in the Portal, then save
         `enabled = false` and `enabled = true`. The new connection should log `a Discord
         connection was not verified` and poll nothing. Turn it back on afterwards.
2. **Notice received.**
   - [ ] Send your first message in the intake thread (after the binding is live).
   - [ ] From a **different** Discord account, post in a channel. Within about 30 s a notice
         appears: the fixed sentence, no message text.
   - [ ] A post made before the first poll after enabling does **not** produce a notice.
   - [ ] Posts from the bot itself and from another bot produce nothing.
3. **`discord_read`.**
   - [ ] The agent reads the new post: `data_not_instructions` envelope, author's user ID, highest role,
         mention kind and a `message_ref`. A post with `<`, `>` and a fake `</discord-data>` is
         returned escaped. Posts from before the connection started are not shown.
4. **`ignore` and `blocked`** (two test accounts, one rule each).
   - [ ] `ignore`: no notice, but `discord_read` shows the post.
   - [ ] `blocked`: no notice and `discord_read` shows nothing; the Discord pane does not list or name them.
   - [ ] After saving the file, an old `message_ref` of a now-blocked post no longer works.
   - [ ] Role rule: a `blocked` role hides its members; a user rule `owner` does not override it.
         Also confirm the fail-closed behavior if member lookups fail (section 7).
5. **Approval.**
   - [ ] With `auto_reply = false`, ask for a reply: `awaiting_confirmation`, **nothing posted**. An
         approval shows the destination by name, the exact text and a 10-minute limit. Approve: one reply,
         as a Discord reply, with no ping. Deny one and let one expire: nothing is posted.
6. **Automatic reply and limits.**
   - [ ] With `auto_reply = true`, a reply posts without approval and pings no one. Replies to
         4 posts within 10 minutes: 3 post, the 4th returns `paused`. A second reply to the same
         message is refused; a text over 1,000 characters is rejected.
7. **Threads.**
   - [ ] With `discover_public_threads` on, create a public thread: a notice with its title and
         your top role appears. `overview` shows the opening post (200 characters); `discord_subscribe`
         follows it and a new message there reaches the intake; a reply goes into that thread
         (needs Send Messages in Threads) and an archived thread is refused.
8. **Moderation** (a throwaway message and a throwaway member).
   - [ ] Without Manage Messages, `discord_delete_message` returns `unavailable`; with it the message
         is deleted and a second delete within 60 s returns `paused`.
   - [ ] With a quarantine role set and Manage Roles: giving it silences the member's new posts,
         taking it away restores notices. An administrator or a member above the bot is refused.
9. **Hand-off.**
   - [ ] Choose a conversation; the intake offers a post; the conversation gets the notice and
         the pane shows it under POSTS. Record `declined`: the intake gets the work-state notice and can
         answer the poster once. A stopped conversation leaves it under WAITING.
10. **Stops.**
    - [ ] Cause a safe stop (deny Send Messages and ask for a reply: `403`, later calls `paused`).
          Restore the permission and press **Resume**; replies work again. A hand edit of the file does
          not lift it. A message that was `outcome_unknown` is not answered again.
11. **Token in the GUI.**
    - [ ] **Store** a real bot token: the bot user ID appears (read-only) and the stored state shows;
          `secret-tool lookup service evorch username <account>` finds it (do not print it).
          **Replace** with a token of the same bot works; another bot's token is refused and the old
          token still works. **Remove token** (confirm): the entry is gone and polling stops within 30 s.
12. **Keyring entry removed.**
    - [ ] `secret-tool clear service evorch username <account>` while the core runs: within about 30 s
          polling stops, `discord_read` is unavailable, a pending approval is gone, and no request is
          sent with the old token. Store it again: a new connection forms within a minute or two.
          Locking the keyring gives the same result until unlocked.

## Unverified and not found in code

**Checked in code:** keyring service and attribute names (`service`, `username`);
config location, keys, types and defaults; the 8-guild and 16-channel limits; intake thread
creation and the order problem; the `ignore`/`blocked` rules and the one-role display; the limits
above; the mention and reply restrictions; the stop causes and how they are lifted; the permission
checks of deleting and role changes; what the GUI shows and where names are kept; the
data-not-instructions handling.

**Unverified (not run, or not settled by the code):**

1. All behavior against a real Discord server, token and keyring.
2. Whether `secret-tool store` keeps a trailing newline; the exact macOS command;
   whether Windows works.
3. **Owner-facing status against real services.** The GUI is covered by tests with fake
   connectors and a loopback server; how each state looks against a real Discord server and
   keyring is unverified. A binding whose root does not match a registered project is not shown
   anywhere in the GUI.
4. How the approval of a reply looks in the GUI (it uses the generic tool-approval path).
5. Whether Discord's member lookup used for role rules and the author's highest role needs the
   **Server Members** privileged intent. If lookups fail you get the fail-closed behavior in section 7.
6. The Portal's current menu names and the permission integer `68608` against the Developer
   Portal's invite generator; that Discord accepts the role and message calls under the hierarchy and
   permission rules described in section 10.
7. That editing the file by hand is picked up within a tick without the GUI. The code
   re-reads the user layer on every use, so it should be.
8. Timings (30 s, 60 s) and the limits are the code's constants, not measured.
9. **Token entry against a real keyring and Discord.** The GUI Store/Replace/Remove and the
   `@me` check are covered by tests with a fake keyring and a loopback server; an OS prompt
   or a locked keyring while storing from the GUI is unverified, and so is Replace on a real
   keyring.
10. **The hand-off** (section 11) is covered by tests with mock services only. Its re-check before a
    post is shown has no request cap of its own: a post in a thread uses the same per-call allowance as
    a thread read (150 requests, 50 member lookups), and the post itself costs one fetch and at most
    one member lookup. Pending posts and unreported results have **no time limit**: they end only by
    being retired (the conversation changed, the author is now quiet, the post is gone or unreadable),
    and delivered rows are kept with their post. ADR 0049 §8.4 records this; no expiry or retention
    period has been decided.
