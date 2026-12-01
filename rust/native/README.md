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
  - Replies, edit/delete own messages (`Up` arrow edits last own message), file picker (`+`) and `Ctrl+V` clipboard image uploads, typing indicators, presence status dots, pins modal, in-channel search (`Ctrl+F`), and Quick Switcher (`Ctrl+R`/`Ctrl+K`).
  - **Voice Channels (DAVE E2EE):** click any `🔊` voice channel to join with Discord Voice Gateway v8, mandatory DAVE MLS end-to-end encryption (`davey`), AEAD `_rtpsize` UDP transport, pure-Rust Opus (`rusty-opus`), and native Windows WASAPI mic/speaker I/O (`cpal`). Shows live voice participants with speaking rings, ping, E2EE lock + privacy code, mute/deafen controls, text-in-voice (`💬`), **right-click per-user 0–200% volume sliders & local mute** (saved per user), and device/gain/volume/VAD settings.
  - **Screen Sharing (Go Live, DAVE E2EE Video):** click the monitor icon in the Voice panel to share any display or application window with Discord Go Live signaling (Ops 18/19/20/22 + dedicated Stream Gateway v8), DAVE E2EE H.264 video (`davey`), RFC 6184 RTP packetization + RFC 4588 RTX retransmission on RTCP NACK, hardware-accelerated encoding (`h264_nvenc` / `h264_amf` / `h264_qsv` / `h264_mf` with automatic `libx264` fallback), DXGI Desktop Duplication with automatic GDI fallback for multi-monitor/USB displays, full quality & FPS modes (**480p / 720p / 1080p / 1440p / Source** × **15 / 30 / 60 FPS** × **Smooth Video / Readable Text / Low Bandwidth**), live quality switching, pause/resume, live telemetry, and click-to-watch `LIVE` badges on streaming voice participants.
  - **Favorited GIFs & GIF Picker (`GIF`):** syncs Discord `settings-proto/2` FrecencyUserSettings protobuf so your favorited GIFs load automatically, star/unstar GIFs directly on chat cards or in Tenor search/trending, and send with one click.
  - **Emoji (`😊`):** every standard emoji drawn as Twemoji images (messages, reactions, picker, jumbo 48px for emoji-only messages), custom server emoji rendered inline (animated too), `:shortcode:` expanded on send, full grouped/searchable picker.
  - **Discord-native chrome:** Phosphor (fill) icon font for the header (search pill, members, pins, ghost pings, switcher, sidebar toggle), user dock (mic / headphones with red slash, settings gear), voice panel, composer (upload, GIF, emoji) and channel icons; Discord-logo home button; white unread pills.
  - **Server rail drag & drop:** drag a server to reorder; drop onto the middle of another server to make a folder (or join one); drag folders by their icon. Right-click a folder to rename, recolor or remove it. Changes sync to the account via `settings-proto/1` (only field 14 `guild_folders` is replaced).
  - **Member list & roles:** Discord's lazy member list (gateway op 37 subscriptions / `GUILD_MEMBER_LIST_UPDATE`) with hoisted role groups, role colors, activity line, owner crown and APP tags. Click a member, name or avatar for a profile card with roles, Mention and Copy ID.
  - **Channel types:** threads nest under their parent, archived threads hide, forum and media channels show a post list (`threads/search`), stage channels join like voice.
  - **Messages & embeds:** system messages (joins, boosts, pins, threads), stickers, forwarded messages, polls (read-only results), component buttons (link buttons open), slash-command "used /cmd" lines, spoiler attachments, galleries of merged image embeds, image-only and video embeds (thumbnail + play), provider/author links/footer icons, markdown with emoji inside embed text and fields.
  - **Quick Switcher (`Ctrl+R` or `Ctrl+K`):** ranked fuzzy search over DMs, channels, threads and servers; Enter opens the top match, Tab autofills it, arrows choose.
  - **Composer Tab completion:** `@member`, `:emoji:` (standard and custom) and `#channel` popups; Tab or Enter accepts.
  - **Identity:** role colors (incl. new role styles' primary color), role icons, server tags, booster gems, avatar decorations and Discord default avatars in chat and the member list. Message authors' member objects are fetched by id (op 8) so history shows real role colors. Profile cards fetch `/users/{id}/profile`: badges (Nitro, booster, HypeSquad...), banner, bio, pronouns, Discord/server join dates, boosting and Nitro since.
  - **Type anywhere:** with nothing focused, typing goes straight into the message box.
  - **Default Discord:** the exe embeds Discord's icon; Start-menu `Discord` shortcuts point at `target\release\dcmod-native.exe` (originals backed up in `%APPDATA%\dcmod-native\original-shortcuts`).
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
