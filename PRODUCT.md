# cc-proxy

## Who it's for

Developers who use Claude Code every day and also pay for another AI coding plan: ChatGPT Plus or Pro (Codex), Kimi, Grok, Cursor, GitHub Copilot, OpenCode Go and others. They work in a terminal, mostly on macOS, and also on Linux and Windows (guess: mostly solo developers).

## What it does

A local proxy that lets Claude Code run on those plans. It runs in the background and opens its monitor when you start it from a terminal. `cc-proxy use <provider>` points every open Claude Code window at the provider. Success: the person keeps working in Claude Code, on the model they chose, and never edits a settings file by hand.

## Why this one

It uses plans people already pay for and can also save API keys. One command switches provider, and open windows follow within seconds. It writes only the `env` block of Claude Code's `settings.json`, and `cc-proxy use direct` puts everything back.

## How people use it

Daily: run `claude` through the proxy. Rare: sign in, switch provider, choose models, change a setting. Source: README. How many people hold more than one account on a provider is unknown. The request for several accounts came from the author hitting a 5-hour limit (guess: common among heavy users).

## What it can and can't do

- Real: sign in with a browser, device code or API key, route by model name, translate streaming and tool calls, show usage for each saved Codex or Kimi account, choose providers and accounts in the monitor, manage rotation and provider fallback, pause new requests or hold streamed Messages requests until the earliest confirmed reset, update itself. New chats share the top 5 ready accounts across providers (`auth.spreadChats` changes the number), the one with the fewest chats in the last hour first. Each chat stays on one account, so the provider's cache keeps working and a large input is not sent cold to a second account.
- Limits: rotation and provider fallback apply to Messages requests before output starts and only after a provider confirms a reset time or says the credit is spent. Automatic reset waiting (`auth.waitForReset`) applies only to streamed Messages requests when `auth.autoRotate` is on and a provider confirmed a reset time; it never guesses limits or waits on out-of-credit accounts. Manual pause (`auth.pauseRequests`) holds new generations while active replies finish, and keeps local token counting, health, usage and configuration working. Encrypted Codex history stays with its account. Each provider controls its own plans, model access and terms; unofficial clients can carry account risk (the README says so). Explicit monitor `--url` connections are read-only.
- Open: account-aware refresh and rotation for Copilot and Cursor.
- Next: weigh the spread by tokens, not by chats, and send the native `/v1/responses` and `/v1/chat/completions` calls through the same place memory. Also: keep spend per account across restarts.

## Voice and brand

Name: `cc-proxy`, lowercase. A small face (see `src/ui.rs`) shows the state: awake, glad, asleep, unsure, hurt. Plain sentences, a command in backticks wherever there is a next step. No em dashes, no hype words.

## Proof on hand

The monitor (`cc-proxy demo` shows it with simulated traffic) and the docs in `docs/src/content/docs`. No user counts or testimonials exist, so none are written.

## Principles

- Nothing changes where Claude Code goes unless a command says so.
- A secret never prints, not in output, logs or screens.
- Every message says what to run next.
- Output is plain text when it isn't a terminal, so scripts and logs stay clean.
- A file the user wrote is never overwritten because it was hard to read.

## Accessibility

Color never carries meaning alone: a word or symbol says the same thing. `NO_COLOR` and `TERM=dumb` are honored. Every screen works with the keyboard only.
