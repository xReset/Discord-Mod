# DCMod Native v2

Native Rust (`eframe` / `egui`) Discord client. Zero telemetry, low RAM, instant UI, and all DiscordMod v1 customizations built in.

## Features

- **DCMod v1 Customizations**
  - **Deleted-message viewer (snipe):** others' deleted messages stay visible painted red; your own deletes vanish normally. Shift+right-click (or context menu -> Remove Locally) drops a sniped message.
  - **Edit-snipe:** captures pre-edit revisions on `MESSAGE_UPDATE`; click `(edited · N)` to expand previous versions.
  - **Ghost-ping snipe:** deleted messages that `@mentioned` you (or `@everyone`/`@here`) highlight orange and log into the **Ghost Pings** drawer with Jump-to-channel.
  - **Copy Avatar & Copy Server Avatar:** right-click any user, avatar, or DM row to copy hi-res 1024px PNG straight to the Windows clipboard (plus per-guild server avatar when present).
  - **Hover-prefetch & channel retention:** hovering a channel/DM (~150ms) warms its messages; visited channels stay cached across switches.
  - **Collapsible sidebars & Zen mode:** toggle Servers (`Ctrl+1`), Channels (`Ctrl+2`), Members (`Ctrl+3`), or hide all sidebars (`Ctrl+\`). No 940×500 minimum window lock.
  - **Close DMs:** click `×` on a DM row or right-click -> Close DM.
- **Discord Core**
  - Authentic Discord dark theme, cozy message grouping, local timestamps, and day dividers.
  - Rich markdown (`**bold**`, `*italic*`, `__underline__`, `~~strike~~`, inline & fenced code blocks, blockquotes, headings, clickable spoilers, clickable links, `<t:unix:style>` timestamps, resolved user/channel/role mentions, custom emoji tags).
  - Inline image attachments (PNG/JPEG/GIF/WebP) with zoomed lightbox modal, non-image file cards, Discord rich embeds, reactions + quick-react bar.
  - Replies, edit/delete own messages (`Up` arrow edits last own message), file picker (`+`) and `Ctrl+V` clipboard image uploads, typing indicators, presence status dots, pins modal, in-channel search (`Ctrl+F`), and Quick Switcher (`Ctrl+K`).
  - **Voice Channels (DAVE E2EE):** click any `🔊` voice channel to join with Discord Voice Gateway v8, mandatory DAVE MLS end-to-end encryption (`davey`), AEAD `_rtpsize` UDP transport, pure-Rust Opus (`rusty-opus`), and native Windows WASAPI mic/speaker I/O (`cpal`). Shows live voice participants with speaking rings, ping, E2EE lock + privacy code, mute/deafen controls, text-in-voice (`💬`), **right-click per-user 0–200% volume sliders & local mute** (saved per user), and device/gain/volume/VAD settings.
  - **Favorited GIFs & GIF Picker (`GIF`):** syncs Discord `settings-proto/2` FrecencyUserSettings protobuf so your favorited GIFs load automatically, star/unstar GIFs directly on chat cards or in Tenor search/trending, and send with one click.
  - **Emoji Picker (`😊`):** standard emojis plus searchable custom server emojis.
  - **Servers & Navigation:** collapsible guild folders, pinned server icon texture cache (1024-entry LRU + REST icon backfill + `.png`/`.webp`/`.gif` CDN retry), voice `🔊` badge on active server, Mark Server/Channel as Read, floating message hover quick-actions (`👍`, `😂`, `↩`, edit/delete), and clickable Online/Idle/DND/Invisible status switcher.
  - Persistent settings at `%APPDATA%\dcmod-native\settings.json` and diagnostic logs at `%APPDATA%\dcmod-native\dcmod.log` (accessible from Settings -> Diagnostics & Logs).
  - Gateway v9 Resume (`Op 6`), Heartbeat ACK tracking, and exponential backoff; concurrent bounded image fetching.

## Token & Run

Store your token once in Windows Credential Manager (never committed, never logged):

```powershell
pwsh -File E:\DiscordMod\rust\set-token.ps1
```

Build and run:

```powershell
cargo build --release --manifest-path E:\DiscordMod\rust\Cargo.toml -p dcmod-native
Start-Process E:\DiscordMod\rust\target\release\dcmod-native.exe
```

Run tests:

```powershell
cargo test --manifest-path E:\DiscordMod\rust\Cargo.toml -p dcmod-native
```
