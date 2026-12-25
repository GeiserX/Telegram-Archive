# Using the viewer

This page walks through the web viewer screen by screen. For signing in and sharing, see [Logins, viewer accounts and share links](access.md). For colours, see [Themes and wallpaper](themes.md). For notifications, see [Live updates and notifications](live-updates.md).

## Filter the chat timeline

Open **Main menu** and choose **Hide messages with pending media** or **Hide service messages**. Both switches start off. This browser remembers them. Changing either switch reloads the chat at the newest messages.

The first switch hides a message while its attachment is waiting for another download attempt. Skipped files stay visible. A brief notice lets you show all messages again. The second switch hides events such as someone joining a group. It works on SQLite and PostgreSQL 16 or later. On earlier PostgreSQL releases, service events remain visible.

Both switches apply to the timeline and searches inside a chat. A direct link can still open a hidden message. Global search, exports, folder membership and the backup keep all messages.

## Layout

The viewer has three panes:

- The **sidebar** on the left holds the chat list and search.
- The **chat pane** in the middle shows the messages of the open chat.
- The **info panel** on the right opens when you click the chat's name or the chat information button in the chat header.

The viewer only reads the archive. It never contacts Telegram. The interface is in English, Arabic, Spanish, Simplified Chinese and Traditional Chinese. See [Main menu](#main-menu).

`VIEWER_TIMEZONE` sets the time zone for every time the viewer shows. It defaults to `Europe/Madrid`. If the zone name is unknown, the viewer logs a warning and uses UTC.

On a desktop you can resize the sidebar and the info panel. Drag the handle between two panes, or focus the handle and press <kbd>Left</kbd> or <kbd>Right</kbd> to move it 16 px at a time.

| Pane | Width |
|------|-------|
| Chat list | 300 to 960 px, a quarter of the window by default |
| Info panel | 260 to 640 px, 320 px by default |
| Messages | always at least 360 px |

Each browser remembers its own widths.

A tablet, from 768 to 1023 px wide, keeps the chat list and the chat side by side. The info panel opens over the chat instead of as a third column, so the messages keep enough width, and the resize handles are hidden. On a touch screen a dimmed scrim covers the rest, and a tap on it closes the panel. With a mouse there is no scrim, and a click on a message shows its details in the panel, as on a desktop. A gallery or a filter that the panel opens closes the panel first. At 1024 px and wider the desktop panes and handles return. Below 768 px the phone layout applies.

## Chat list

The top of the sidebar shows folder tabs under the search field. **All Chats** comes first, then one tab per Telegram folder, with the folder's emoji when it has one. Hover a folder tab to see its chat count; a screen reader reads it with the tab's name. The tabs only appear when the archive holds at least one folder. In All Chats, an **Archived Chats** row appears when you have archived chats in Telegram. Inside Archived Chats the tabs hide, a row at the top names the list and counts its chats, and its back arrow returns to the list.

=== "Desktop"

    ![Archived Chats open in the sidebar, with a back arrow and the chat count](../images/screenshots/archived-chats.png){ width="400" }

=== "Phone"

    ![Archived Chats on a phone](../images/screenshots/archived-chats-mobile.png){ width="300" }

Chats load 50 at a time. Scroll down and the next 50 load. Each row shows the chat's name and the date of its last message. Under the name is the chat's newest message, the way Telegram's own list shows it:

- In a group, the sender's first name comes first, for example `Esme: Perfect, save me a seat`.
- Your own message starts with `You:`, in a group and in a private chat.
- A message with no text is named by a word: `Photo`, `Video`, `Voice message`, `Video message`, `File`, `Sticker`, `GIF`, `Location`, `Contact` and so on. A caption shows instead of the word. A poll shows its question.
- A message deleted in Telegram is skipped, so the line shows the newest message the chat still has in Telegram. The chat itself still shows the deleted one with its mark.

The preview shows only what you could open in the chat: a viewer limited to some accounts or chats, a share link and a login without downloads see the preview of the chats they can open. A chat with no message to show keeps the line it had before 9.0: a group or a channel shows what kind of chat it is and its member count, for example `group · 24 members`, and a private chat shows the person's username, or `private chat` when there is none. On every other row that line is the tooltip of the preview, and the info panel shows the member count or the kind of chat under the chat's name. A group's username and the chat's Telegram id are in the info panel.

When you can see more than one Telegram account, each row carries a tag with the account's label, in the style of Telegram's folder tags: each account keeps its own colour. A chat held by several accounts shows the first account's badge plus a `+N` count; the other account names are in the tooltip. The chat header names the account after the member count. In a group or channel that more than one archived account holds or writes in, a message from one of those accounts names it before its time, in the colour of its tag. A private chat between two archived accounts is one row per account, each drawn from that account's side, as in the Telegram apps. See [Multiple accounts](../configuration/multiple-accounts.md).

![The chat list with a tag per account](../images/screenshots/chat-list-desktop.png)

Under the archive's name the sidebar says how fresh the archive is:

| Line | Means |
|------|-------|
| Backed up today at 17:42 | the time of the last backup |
| Live · full pass today at 03:00 | the [listener](../configuration/listener.md) is running, so new messages arrive as they are sent. The time is when the last full pass started. It stays Live while a full pass runs; point at it to read whether one is running. A listener counts as running while the backup stamps its heartbeat, every 30 seconds, so a stopped or killed backup leaves Live within about three minutes. |
| Backing up… | a backup is running now and no listener is |
| Last backup did not finish | the master login only: the last run stopped before its statistics step. Click the line to open [Archive status](#archive-status). |
| No backup yet | no backup has run |

The button beside it, a list with a small clock, opens [What changed](#what-changed). The three lines open the [main menu](#main-menu).

## Search

One field at the top of the sidebar searches chats and messages together. Results appear 300 ms after you stop typing.

- **Chats** match on title, first name, last name or username.
- **Messages** use full-text search that matches the start of words. The newest match comes first. Results load 20 at a time as you scroll, and the list stops at 5,000 with "Showing the first 5,000 matches". The Messages header shows the current hit and the total ("1 of 704"), with Previous and Next buttons that stay in the search and open the neighbouring hit. Clicking any message hit selects that hit and updates the counter.

Use <kbd>Up</kbd> and <kbd>Down</kbd> to move through both sections, <kbd>Enter</kbd> to open a result, and <kbd>Esc</kbd> to clear the field. A second <kbd>Esc</kbd> leaves the field.

A hit found in a voice transcript carries a small transcript mark and the word "transcript". A voice message with no caption reads "Recording · matched in its transcript". A hit on a message deleted in Telegram carries a trash mark and "deleted".

If the archive has no full-text index yet, the message section says so. The index is created by the database migrations, which shipped in 8.3.0. The backup image applies them when its container starts. On a pip install, run `telegram-archive migrate`. A SQLite build without FTS5 keeps the older substring search.

You can paste a Telegram link into the field. A `t.me/c/<id>/<msg>` or `t.me/<username>/<msg>` link opens that message when the chat is in the archive. Otherwise the sidebar says "That link points at a chat this archive does not hold".

Inside an open chat, the search button in the chat header opens a field that searches that chat only, with the same 300 ms delay. On a phone the field covers the header. Press <kbd>Esc</kbd> or the close button to clear it. As in Telegram Android, the search panel sits at the bottom of the message area and shows the current hit and the total ("1 of 704"); the up/down buttons float at its right edge. The up control moves to the older hit and the number rises; the down control moves to the newer hit and the number falls, with the down control off on the newest hit and the up control off on the oldest. The chat stays the whole conversation: the viewer loads the messages around the current hit, scrolls to it and marks the query, and the up/down buttons walk the hit list. Until the count arrives the counter shows "…", never "No results". If the count fails, the counter counts the hits loaded so far and adds a "+" while more exist ("1 of 50+"); each page that loads raises it, and the "+" goes when the last page arrives. "Show as List" opens a compact list of the hits, where the counter reads "<total> results". Choosing a row returns to the chat around that hit and updates the counter; "Show as Chat" returns to that context. The counter moves on the click and the message opens when its page arrives, so repeated clicks are not lost. When the next hit is just beyond the loaded window, the older page grows the timeline and the view scrolls there; a farther hit lands instantly, never as a smooth pull-down. Moving past the loaded page loads the next older page; the total still describes the whole search. The same panel covers the Deleted only and Edited only lists.

Clicking a `#hashtag` or `$cashtag` opens the Android tag search with This Chat / My Messages / All Chats under the search field. It starts on This Chat in list mode, showing "<total> results"; "Show as Chat" switches to the whole chat with the current hit and its exact-tag total ("1 of 724") and the up/down controls, and "Show as List" returns to the results. My Messages and All Chats are cross-chat lists; choosing a row opens its message. Typing a tag into the search field does the same; typing plain text returns to the normal chat search.

![Global search for "trail" with message hits in the sidebar and the chat opened at the clicked hit](../images/screenshots/search-results.png)

## Reading messages

The chat header shows the member count, for example `24 members` or `4,812 subscribers`. When the archive has no count, it shows what kind of chat it is, such as `private chat`. Inside a forum topic the header shows the topic's name, with the forum and its message count under it.

Messages from one sender in a row form a run. In a group, the sender's name sits on the first bubble and their photo beside the last. A run ends when someone else writes, at a new day, or when the same sender writes again more than 15 minutes later.

### Text

Messages keep their Telegram formatting: bold, italic, underline, strikethrough, code, preformatted blocks, quotes and spoilers. Click a spoiler, or focus it and press <kbd>Enter</kbd> or <kbd>Space</kbd>, to reveal it.

Only `http`, `https` and `tg` links are clickable. Mentions are highlighted. Web addresses that start with `http://` or `https://` become links even without formatting. Email addresses become links when Telegram marked them as such.

A `#hashtag` or `$CASHTAG` opens a tag view with three tabs: **This chat**, **My messages** and **All chats**.

### Message actions

Right-click a message, or long-press one on a phone, for the same read-only actions: copy its text, copy a link to it, open or download its media, go to the message it replies to, open the chat it was forwarded from, open the edit history and sender details, and open its information. **Open forwarded from** shows only when the archive can open the original chat. The phone presents the same list as a bottom sheet.

Links, pictures, players and buttons keep the browser's own menu, and so does text that you selected in the message. Right-click the bubble's text or the space beside the bubble for the message menu. <kbd>Shift</kbd>+right-click always opens the browser's menu. While the menu is open, a right-click on another message opens that message's menu. On a phone the long press works the same way: on text and on the empty part of the row. A press that selects text leaves the selection to the system.

### Replies and forwards

A reply shows a quote of the message it answers: the sender's name and one line of the text, beside a bar in the quote colour. Click the quote to jump to the original. When the original was deleted in Telegram, a small trash follows the name; the archive still has its text, so the quote shows it.

A forward shows "Forwarded from" and the source on two plain lines. When the source chat is also in the archive, a link icon follows its name. Click the header to open the original message.

![Replies with quoted context, an edited message and a forward from a channel](../images/screenshots/chat-replies-forward.png)

### Albums

Photos and videos sent together render as one grid:

| Items | Grid |
|-------|------|
| 2 | two columns |
| 3 | two on top, one below |
| 4 | two by two |
| 5 or more | three columns |

The caption comes from whichever item carries it. The viewer renders only the first message of an album and does not show reactions on the other messages.

![A four-photo album with its caption under a day separator](../images/screenshots/chat-album.png)

### Media

Photos, videos and GIFs take the size Telegram Desktop gives them. The picture is scaled down to fit 430 px each way. A GIF fits 320 px. On a phone the limit is three quarters of the screen width, and in a narrow window the box is never wider than a bubble may be there. A picture is at least 100 px each way, and at least 200 px wide when its bubble also holds a name, a caption, a reply, a forward, reactions or an edit mark. Only these minimums make the box larger than the picture: a 50 px picture is drawn at 100 px, as in Telegram Desktop. The caption wraps under the picture, and a long name is cut, so the bubble is as wide as the picture.

The box comes from the size the archive stored with the file, so the chat does not move while pictures load. A picture that would lose more than a quarter of its height to fill its box, or any of its width, is drawn whole on a plain tint instead of cut: a panorama, or a small picture in a 200 px bubble. A photo stored without its size, which releases before 7.32.0 did for photos from the full pass, shows a 4:3 box until the file loads, and then takes its real shape; [`check-media --repair`](../reference/cli.md#check-media) stores the size from the file. An album is 400 px wide.

- **Round videos** play in place in the chat as a circle, muted, while they are on screen. Click one to turn the sound on or off. From Shared media, a round video tile opens in the lightbox.
- **GIFs** loop while they are on screen and pause when you scroll away.
- **Stickers** show at Telegram's size, at most 200 px wide and 192 px tall, with no bubble. A `.webp` sticker is a picture. An animated sticker (`.tgs`) and a video sticker (`.webm`) loop while they are on screen and stop when you scroll away, as in the Telegram apps. At most four animated stickers play at once. The newest to come into view play first, and the others hold still until one stops. Click, tap or hover a sticker that holds still to play it, or focus it and press Enter. With reduced motion turned on in your system, stickers hold their first frame and a click plays one once. Safari and every browser on iPhone and iPad cannot draw the clear background of a video sticker, so there it shows the text "Video sticker". An animated sticker in a browser too old to unpack it shows "Animated sticker". When your login may download files, that text is a link that downloads the sticker.
- **Polls and quizzes** show each answer with a percentage bar and the total votes, as the archive last saw them. A closed poll reads **Final results**. When the votes differ from the first capture, a quiet "updated" and the time the archive saw them follow the poll's kind; hover it for the full date. The first capture is kept.
- **Locations, venues, live locations and shared contacts** show as cards. See [Locations and contacts](#locations-and-contacts).
- **Dice, invoices, stories, giveaways and games** show as a chip.
- **Link previews** show the archived card with site name, title, description and image. When Telegram changed the card after the first capture, the newest card is shown with a quiet "updated" line and the time the archive saw it.

#### Locations and contacts

A location, a venue, a live location and a shared contact each show as a card in the bubble, the way the Telegram apps draw them.

- **Map.** When the archive kept the map picture of a location, a venue or a live location, the card shows it on top, with the pin on the point, the way the Telegram apps do. The map picture is explained below.
- **Location.** A pin, the word Location, the coordinates to six decimals and, when Telegram sent it, how accurate the point is (`± 25 m`).
- **Venue.** The place's name on one line and its address on up to two.
- **Live location.** The sender's picture in the pin and when the archive last saw a position, for example `Last position, updated yesterday at 20:14`. While the sharing period has not run out, a second line says until when, or `Sharing until turned off`. The archive does not follow a live share as it moves, so the card never says the share is live now.
- **Contact.** The initials in a coloured circle, the name and the phone number. The phone button calls the number on a device that can, and the copy button copies it.

Click a location, venue or live location card to open the place on [OpenStreetMap](https://www.openstreetmap.org) in a new tab. OpenStreetMap needs no account, its pages carry no ads or ad trackers, and its map data is open. The viewer loads no map tiles and sends nothing anywhere until you click, so the page you open is the only one that sees the coordinates. The copy button beside the card copies the coordinates instead.

**The map picture.** The Telegram apps draw a location as a small map that Telegram's own servers render for the point. The backup asks Telegram for the same picture once, when it first stores a location, a venue or a live location, and keeps it as that message's media file. The viewer serves it from the archive like any other file, so no map server and no other third party sees the point, and the picture still shows after Telegram stops serving it. It is 640 by 480 pixels, at the zoom Telegram uses, with the pin drawn by the viewer over the centre.

The picture follows the media rules: `DOWNLOAD_MEDIA=false` and a chat in `SKIP_MEDIA_CHAT_IDS` fetch none, and neither does the listener with `LISTEN_NEW_MESSAGES_MEDIA=false`. A login without downloads gets the card without the picture. When Telegram serves no picture for a point, or the picture fails to load, the card shows the pin and the lines as before. When the backup reads a live location again at a new position, it keeps the picture of that position as well and shows it, as the Telegram apps show the latest position. The earlier picture stays on disk. The listener updates the position in the text but takes no new picture, so until the backup reads the message again the picture can show an earlier position than the line under it. Messages archived before this release get their picture from [`backfill-details --apply`](../operations/maintenance.md#fill-old-locations-contacts-polls-and-edit-flags).

A card says `Location unavailable` when Telegram sent the location without a point. A message archived before the archive kept these details shows the card with `Details not archived` and no link, until [`backfill-details`](../operations/maintenance.md#fill-old-locations-contacts-polls-and-edit-flags) reads it from Telegram again. An older release left an empty placeholder file on some of these messages; the viewer ignores it and never offers it as a download, and the same command clears the leftover path. A poll archived without its details shows a Poll chip with `Details not archived`, and the same command fills it in.

A login without downloads still sees the coordinates and phone numbers: they are the message's content, like its text.

=== "Desktop"

    ![A venue and a location in a private chat, each with its map picture on top](../images/screenshots/location-cards.png)

=== "Night"

    ![The same cards in Telegram Night](../images/screenshots/location-cards-night.png)

=== "Phone"

    ![The venue and the location with their map pictures on a phone](../images/screenshots/location-cards-mobile.png){ width="300" }

When a file is not in the archive, a placeholder takes its place in the same shape: a photo, a video or a GIF takes the box the file would take, a round video its circle, and a voice message, an audio or a document its file row. A ring in the middle holds a sign for the reason, and two lines say what it is and why, with its size when the archive knows it, for example `24 MB · over the download limit`. The ring is not a button: nothing downloads from here. A file missing from the archive disk, the one fault among the reasons, shows an amber disc instead: the server could not open the file, because it is gone or because the viewer has no right to read it. A file that the server has but your browser cannot draw, such as an iPhone photo sent as a file, shows as a normal file row that you can download. A video, and any file in an album, stays a tile, and the download is in the view that opens. [Why media is missing in the viewer](../configuration/media.md#why-media-is-missing-in-the-viewer) lists each reason and the setting behind it. In a box too short for the ring above the two lines, such as a panorama on a phone, the lines sit beside a smaller ring, and the second line gives the reason alone, without the size, on up to two lines.

=== "Desktop"

    ![A photo over the download limit, a filtered document, a photo not downloaded yet and a video missing from the disk](../images/screenshots/media-missing.png)

=== "Phone"

    ![The same placeholders on a phone](../images/screenshots/media-missing-mobile.png){ width="300" }

Voice messages and other audio can carry a transcript that opens under the player. See [Voice transcription](../configuration/transcription.md).

### Reactions, edits and deletions

Reactions show as chips with the emoji and its count. A custom emoji, the premium kind from an emoji pack, is drawn as its picture once the archive has fetched its file: within about five minutes when the listener saw it, otherwise after the next backup run, and an animated one moves while it is on screen. At most three animated custom emoji move at once, apart from the four stickers, and under reduced motion they hold their first frame. Until the file is there, or in a browser that cannot play its kind (Safari and browsers on iPhone and iPad draw no video emoji), the chip shows the ordinary emoji Telegram gives as its meaning, or a theatre-mask placeholder when the archive does not know it yet. Copying or selecting the chip gives that ordinary emoji too. An emoji Telegram draws in the colour of the text shows its ordinary emoji. In the reactions taken back and in What changed, a custom emoji shows its first frame and does not move.

A custom emoji inside a message's text is drawn the same way, at the size of the text's emoji. Copying the text gives the ordinary emoji in its place. In the edit history, an animated or video custom emoji shows its first frame and does not move.

A reaction taken back stays in the archive. After the live chips, a quieter chip with no fill and a dashed edge holds an undo arrow and how many reactions were taken back. Click or tap it, or reach it with <kbd>Tab</kbd> and press <kbd>Enter</kbd>, to show them: each emoji with how many went and when the archive noticed it gone, for example "1 · 17:33", or "1 · Sep 2, 20:55" when that was on a later day. Click it again to hide them. The time is when the backup or the listener saw the reaction missing, not when it was taken back, and the archive does not know who took it back: it stores counts per emoji. "Taken back" covers every way a reaction leaves Telegram's count: the person removed it, their account was deleted, or an admin turned that reaction off for the chat. A count that drops without reaching zero is listed too, as how many went of how many there were: "2 of 7 · 11:14". A reaction taken back and given again stays in the list with when the archive saw it again: "1 · 11:08, back 11:12". Each emoji shows its latest drop. The archive keeps every state it saw, and the [export](#export-a-chat) carries them all.

=== "Desktop"

    ![A photo with three live reactions, then the chip for three reactions taken back, open: a faded heart with "2 of 7 · 13:11" and a faded surprised face with "1 · 13:08, back 13:09"](../images/screenshots/reactions-taken-back.png)

=== "Phone"

    ![The same chips on a phone, and an outgoing message whose only reactions were taken back](../images/screenshots/reactions-taken-back-mobile.png){ width="300" }

An edited message shows a small pencil before its time, with the number of earlier texts the archive kept: a pencil and "2" before 08:52 means two earlier versions. The time is still the time it was sent. A message Telegram marks as edited but whose earlier text the archive never saw shows the pencil alone. A message archived before 9.0 can show the pencil alone for a reaction, because Telegram moves the edit time when the reactions change; [`backfill-details`](../operations/maintenance.md#fill-old-locations-contacts-polls-and-edit-flags) removes those pencils. The pencil's name, read by a screen reader and shown when you peek, gives the time of the last edit by Telegram's clock, for example "Edited at 08:57, 2 earlier versions kept", or "Edited on Oct 1 at 09:05" when the edit came on a later day.

Rest the pointer on the pencil, reach it with <kbd>Tab</kbd>, or press and hold it on a phone, to peek at the text before the last edit, with the time it was written and the words that edit removed struck through. **See all 3 versions** opens the history. The peek closes when you move away, tap elsewhere or press <kbd>Esc</kbd>.

![A popover over the pencil: "Edited at 10:57, 2 earlier versions kept", the text before the last edit and See all 3 versions](../images/screenshots/edit-peek.png)

Click the pencil to open the **Edit history**. On a wide screen it opens beside the chat, which stays readable, and the message it belongs to is highlighted there. On a phone it opens as a sheet from the bottom, with the message above it. The versions run down a timeline, oldest first: "08:52 Sent", "08:54 Edit 1 · 2 min later", "08:57 Edit 2, current · 3 min later", with the date when an edit came on another day. Each text sits on a card, the current one tinted, with its own formatting, the way the bubble drew it then. The words each edit added are underlined on a green tint and the words it removed are struck through, and a key under the header says so. An edit that changed only the formatting, such as a word made bold, says "formatting only". The archive can miss edits: the sync, a backup or an import reads only the text current at that moment, so several edits between two reads leave one version, and a message archived after it was edited has no earlier text. When a version came from one of those, or was kept before the archive recorded where each version came from, the header says "at least 3 edits" and the edits drop their numbers. When the first text the archive kept was already an edit, the first card also reads "First seen, already edited". The listener sees each edit only while it runs: edits made while it was away reach it as one, and the numbers cannot show that. It lists up to 100 earlier texts. <kbd>Esc</kbd> or the cross closes it, and focus goes back to the pencil. A message with the pencil alone opens the history too, which says the archive did not see an earlier version.

Telegram lets a sender replace the photo or file of a message. The archive keeps the old one and downloads the new one beside it, and the bubble shows the new one. In the edit history the version that had the old media shows it above its text, a thumbnail for a photo, "Earlier video" or "Earlier audio" for those, and "Earlier file" with its name for anything else, each of which opens the file; the current entry then shows the current media too, so you can compare them. An edit that replaced the media and kept the caption is an edit with the same text. With the listener running, a chat open while the edit arrives shows the new media at once, for an older message too and while a search, a filter or the pinned messages are open. Without the listener it shows once the chat reloads. A login without downloads sees the kind of media, not the file.

=== "Telegram Day"

    ![The edit history beside the chat, with the edited message highlighted and the versions on a timeline](../images/screenshots/edit-history.png)

=== "Telegram Night"

    ![The edit history in Telegram Night](../images/screenshots/edit-history-night.png)

=== "Phone"

    ![The edit history as a sheet from the bottom of a phone, under the edited message](../images/screenshots/edit-history-mobile.png){ width="300" }

To see every edited message of a chat, open **More actions** and choose **Edited messages**, under **Deleted messages**. The item shows the chat's count and is hidden when the chat has none. It opens the chat search in an **Edited only** mode, the same way as **Deleted only**: the chat shows only its edited messages, newest first, with their days, each headed "Edited · 08:57" and **Show in chat**. The search field narrows them further, and the pressed **Edited only** chip, the search's close button and <kbd>Esc</kbd> leave the mode. On a phone, the **Edited messages** row of the chat's info panel does the same. A message counts as edited when Telegram marks it or the archive kept an earlier version of it, so the count, the list and the pencils agree. Telegram also moves a message's edit time when only its reactions change, and flags that edit as one not to show. A message with such an edit and no earlier text kept gets no pencil and is not counted, as in Telegram's own apps.

=== "The menu"

    ![More actions with Deleted messages and Edited messages, each with its count, then What changed in this chat, Copy chat link, Export chat and Expand all transcripts](../images/screenshots/edited-menu.png)

### Deleted messages

A deleted message stays in the chat, folded to one line in its place. The line holds a trash, what was deleted, the time and **Show**. What was deleted reads "Deleted message", "Deleted photo", "Deleted video", "Deleted voice message", "Deleted sticker" or "Deleted file". The line sits on the message's side and takes a red tint, so a deletion stands out while you scroll. In a group it names the sender at the start of a run; on a phone the avatar beside it does.

**Show** opens the message with its text in full. The bubble keeps the red tint, and the head of the bubble reads "Deleted · 21:59", at the end of the sender's line or on a line of its own. **Hide** folds it again. The time in the corner of the bubble is still the time it was sent. The viewer remembers what you opened until you reload the page. A message you reach by a jump opens by itself, whether the jump came from a reply quote, **Go to message**, a search hit, a link to the message or **Show in chat**. While the chat search is on, every message it finds shows open.

The deletion time is when the archive noticed the deletion. Telegram does not say when a message was deleted, and the tooltip says so. The listener notices within seconds; the backup's check notices at its next run, so the time can be days later. When it falls on another day than the message, the date shows too: "Deleted · Sep 29, 21:59".

On a photo with nothing else, the header rides the top corner of the picture. An album with some pictures deleted keeps its live pictures in view and reads "Picture deleted" at its head; it folds only when all of it was deleted. A reply to a deleted message keeps its quote, with a small trash after the name. The info panel shows the deletion as a fact, "Deleted in Telegram" with its date.

=== "Telegram Day"

    ![A folded deleted message above an opened deleted photo that reads "Deleted · 03:06" at its head](../images/screenshots/chat-deleted.png)

=== "Telegram Night"

    ![The same deleted messages in Telegram Night](../images/screenshots/chat-deleted-night.png)

=== "Phone"

    ![A deleted message on a phone, opened to show its text](../images/screenshots/chat-deleted-mobile.png){ width="300" }

To see every deletion of a chat, open **More actions**, the three dots in the chat header, and choose **Deleted messages**. The item shows the chat's count and is hidden when the chat has none. It opens the chat search in a **Deleted only** mode: the chat shows only its deleted messages, open, with their days, and the search field narrows them further. Each one has **Show in chat**, which leaves the mode and goes to the message in the chat around it. The pressed **Deleted only** chip under the header removes the filter; the search's close button and <kbd>Esc</kbd> leave too. On a phone, the **Deleted messages** row of the chat's info panel does the same.

=== "The menu"

    ![More actions with Deleted messages and Edited messages, each with its count, then What changed in this chat, Copy chat link, Export chat and Expand all transcripts](../images/screenshots/deleted-menu.png)

=== "Deleted only"

    ![The chat search in its Deleted only mode, listing the chat's two deleted messages](../images/screenshots/deleted-only.png)

The archive only learns about deletions when the listener runs with `LISTEN_DELETIONS=true` or the backup runs with `SYNC_DELETIONS_EDITS=true`. Both are off by default. With `DELETION_MODE=soft`, the default, the row is kept and marked. With `hard` it is removed.

### Service messages

Joins, title changes and other chat events show as centred pills. Click the name of the person who did it to open their details. An event deleted in Telegram ends with "· deleted".

When a group was converted to a supergroup, a banner says "This group continues as a supergroup" or "Migrated from `<title>`".

## Moving through time

### Pinned messages

A bar under the chat header shows the current pinned message. When more than one message is pinned, it reads "Pinned message #2" and its line splits into one segment per pin, up to four, with the one shown in the accent colour. A pinned photo or file with no text reads "Photo", "Video" and so on. Click the text to scroll to that message and move the bar to the next pin. This only works for a pinned message already loaded in the pane. For older pins, click the list button to open the view of every pinned message, titled for example "3 pinned messages".

### Jump to the newest message

A round button with a down arrow appears in the bottom right corner. It shows when you scroll more than 200 px above the newest message, or when new messages arrive that you have not seen. A badge counts the unseen messages, up to 99+. Click it to return to the newest message. New messages that arrive while you read never move the view.

### Jump to a date

While you scroll, a pill at the top of the pane shows the day you are looking at. It fades away 1.2 seconds after you stop. Click it, or any date separator, to open **Jump to date**, a month calendar. Days that have messages are in bold text; days without are grey. A grey day still opens: the jump lands on the next message after it and says so. Today has a ring and the day you are viewing is filled. One click on a day jumps there and closes the calendar. Click the month's name to see the year's twelve months, with the year between two arrows, and pick a month from there. **First message** jumps to the oldest message the archive holds. The latest date you can pick is today in `VIEWER_TIMEZONE`.

The arrow keys move between days, <kbd>Page Up</kbd> and <kbd>Page Down</kbd> between months, and with <kbd>Shift</kbd> between years. <kbd>Enter</kbd> jumps and <kbd>Esc</kbd> closes. While the calendar checks which days hold messages, it says "Checking dates…". If the check fails, it says so. On a phone the calendar is a bottom sheet.

=== "Desktop"

    ![Jump to date with the days that hold messages in bold](../images/screenshots/jump-to-date-desktop.png)

=== "Phone"

    ![Jump to date as a bottom sheet on a phone](../images/screenshots/jump-to-date-mobile.png){ width="300" }

At the top of the loaded history the pane says "Nothing older in the archive", and when the archive knows it, the date of the first message. The archive can start later than the chat itself.

### Links to a message

An open chat writes `?chat=<ref>` to the address bar (and `&msg=<id>` while on an opened message link), so reloading or sharing the URL returns to that chat. To copy the chat's address, open **More actions** in the chat header and click **Copy chat link**. On a phone, copy the link from the address bar, without `&msg=...` if it has one.

Every message also has an address of the form `/?chat=<ref>&msg=<id>`. Opening it loads the chat around that message. If a network or server error stops the message from loading, reloading the page tries the link again, until you open another chat or topic.

To get a message link, select the message with the info panel open, or open the sender's details, and click **Copy message link**. A notice says "Link copied". On a plain `http` address the browser does not allow copying, so the link appears in the notice instead.

The link names the chat by its chat ref, not its Telegram chat id. A chat ref is a random 22-character handle that never changes.

## Forum topics

Opening a forum shows its topics first, under a row with the forum's name and how many topics it has. Each topic has its icon and its message count. A closed topic has a lock before its title, and a pinned one a pin at the right end of its second line, as in Telegram. Topic 1 is **General**. When the archive holds no topics for the forum, **View all messages** opens the whole chat.

![A forum with its topics in the sidebar and one topic open](../images/screenshots/topics.png)

## Shared media

The **Shared Media Gallery** button in the chat header opens the chat's files in three tabs:

| Tab | Holds |
|-----|-------|
| Photos & Videos | photos, videos, GIFs and round videos, as a grid |
| Voice | voice messages and audio, with a filter box that matches the file name or the transcript |
| Files | documents, each with its type, size and day, and download and show-in-chat buttons |

A tab with nothing in it is left out.

Items load 50 at a time, and the next 50 load as you reach the end. A **Load more** button at the end does the same, for when the Voice filter hides a whole page. Photo and video previews load a few at a time in grid order, for the tiles of every page.

A photo or video whose message was deleted in Telegram carries a dark pill in its tile's bottom left corner, the same pill a photo's time uses in the chat, with a trash and the word "deleted". Small tiles show the trash alone. Hover the tile to see when it was deleted.

Photos, videos and GIFs open in the lightbox. It shows the sender, the date and the caption, and "deleted" after the date when Telegram deleted the message, whether you opened it from the chat or from here. **Show in chat** closes it and goes to the message in the chat around it, leaving the pinned-only view or an in-chat search if one is open. A round video tile opens in the lightbox like other videos, so the counter matches the **Photos & Videos** tab total; **Show in chat** goes to its message. In the chat itself, round videos still play in place. Press <kbd>Esc</kbd> to close the lightbox and <kbd>Left</kbd> or <kbd>Right</kbd> to move between items. Pictures add zoom: use the controls, the mouse wheel, a double-click, or a pinch on a phone; drag a zoomed picture to pan, as far as its edges. While a picture is zoomed on a phone, a tap on its sides does not move to the next item. Files have a download button and a go-to-message button. Download buttons are hidden for [no-download logins](access.md#no-download-logins).

How thumbnails are made and cached is on [Media downloads](../configuration/media.md).

![Shared Media with the Photos & Videos tab open](../images/screenshots/media-gallery.png)

## Info panel

Click the chat's name in the header to open the info panel, for a private chat, a group, a channel or a topic alike. On a phone the chat's photo beside the name opens it too. When the panel is already open, the name scrolls it back up to the chat. The chat information button opens and closes it. When you close the panel with the close button or Escape, focus goes back to what opened it. When you close it with the chat information button, focus stays there.

The info panel shows the open chat, in rows the way Telegram's info page writes them:

- avatar, name, and member or subscriber count
- **Earlier photos**: the profile photos the archive recorded before the current one. Each circle's tooltip says when the archive saw it. Click one, or the avatar, to page through them all in the lightbox, the current photo first.
- description or bio, username and Telegram ID
- the account tags, when more than one account is visible
- **In the archive**: messages, media files, **Media size** (every media file of the chat, downloaded or not), **Deleted messages** and **Edited messages** (deleted in Telegram or edited, which the archive kept), and the oldest message. Click **Deleted messages** or **Edited messages** to list them in the chat, and the oldest message to jump to it.
- shortcuts into the shared media

With the panel open, click a message to select it. On a touch screen, or in a window under 768 px wide, tap a message's time or its "deleted" mark instead: the panel opens on that message. The panel then also shows:

- sender and sent time
- when it was edited; with earlier versions the row opens the edit history
- when Telegram deleted it, with "The archive kept this message."
- pinned state
- the message it replies to and the forward source
- where its transcript came from
- **Copy message link**
- **Technical details**, closed until you open it: the message id, the album id and the sender id
- its files, each with a thumbnail, its type, length and size, the reason when the archive does not have it, and a download button

With the panel open, <kbd>Up</kbd> and <kbd>Down</kbd> move the selection to the next message, and <kbd>Esc</kbd> closes the panel.

=== "Desktop"

    ![The info panel with the archive's figures and earlier photos](../images/screenshots/info-panel-desktop.png)

=== "Phone"

    ![The info panel as a page on a phone](../images/screenshots/info-panel-mobile.png){ width="300" }

The lightbox for earlier photos counts them, for example "2 of 3", and each caption says when the archive saw that photo. The archive keeps every profile photo it sees, so a photo changed or removed in Telegram stays here.

=== "Desktop"

    ![An earlier profile photo in the lightbox, with the day the archive saw it](../images/screenshots/avatar-history.png)

=== "Phone"

    ![Earlier profile photos on a phone](../images/screenshots/avatar-history-mobile.png){ width="300" }

The master login also sees each file's **Archive path** with a copy button. Other logins do not.

### Open and Show in folder

Both buttons are optional and only appear for the master login. Use them only when the viewer runs directly on your own computer, outside Docker. Pass each command explicitly to the viewer in its environment. The stock Compose file does not pass these settings through.

- `MEDIA_OPEN_CMD` enables **Open** for images, videos, audio and PDF files.
- `MEDIA_OPEN_PATH_CMD` enables **Show in folder** for any file type.

The viewer runs the command with `/bin/sh -c` on Unix or `cmd /d /v:on /c` on Windows. It passes file names through environment variables. Each placeholder becomes a reference to the corresponding variable in the command.

| Placeholder | Environment variable | Value |
| --- | --- | --- |
| `%PATH%` | `TA_OPEN_PATH` | Full file path |
| `%DIR%` | `TA_OPEN_DIR` | Folder that contains the file |
| `%FILENAME%` | `TA_OPEN_FILENAME` | File name without the folder |

Pass each placeholder as a file argument, as in `xdg-open %PATH%` or `explorer.exe /select,"%PATH%"`. Only path characters and quotes can share a word with a placeholder. The viewer rejects pipes in commands with placeholders and redirects that use a placeholder as the target.

At startup, the viewer checks for commands that could run a file name as code. It rejects a placeholder as the program name, as code for an option such as `-c` or `/c`, or as an argument to `eval`. The viewer logs the reason at startup and the button returns an error.

The check cannot catch every way a program might treat a file name as code. For more complex commands, call your own script and have it read the environment variables directly.

```bash
# macOS example for a native run
export MEDIA_OPEN_CMD='open %PATH%'
export MEDIA_OPEN_PATH_CMD='open -R %PATH%'
```

!!! warning "These buttons run a shell command on the viewer host"
    Anyone who can use them runs that command. See [Commands that run on the viewer host](exposing.md#commands-that-run-on-the-viewer-host).

## Audio player

Playing a voice message or an audio file opens one player bar for the whole app. It has previous and next buttons, a seek bar and speeds of 0.5x, 1x, 1.5x and 2x. The speed buttons are hidden on screens narrower than 640 px.

Voice and music each keep their own speed. Playback continues when you switch chats. When one item ends, the player moves on to the next audio in the chat.

[No-download logins](access.md#no-download-logins) cannot play audio. Their play buttons are dimmed, the duration line says "playback off for this login" ("this link" through a share link), and the player bar does not appear.

## What changed

The list button with a small clock in the sidebar header opens **What changed**, after Telegram's Recent Actions. A dot on the button means there are entries newer than the last time you opened it in this browser, and the main menu's **What changed** row counts them. On a wide screen the feed takes the chat's place and the chat list stays usable: opening a chat leaves the feed. On a phone it is a page with a back arrow.

The feed lists deletions, edits, new voice transcripts and, when you ask for them, reactions taken back, newest first, grouped by day. Each entry is a line such as "Deleted in Weekend Hikers · 17:57" over the message, drawn as a bubble with its sender's name. The line always names the chat; for a private chat that is the other person, even when they sent the message. A deleted message carries its deleted mark. An edited one shows its earlier text as a quote above the current text, and with more than one earlier version, a button that opens the edit history. A transcript shows its text under a recording row. A reaction taken back shows the bubble's dashed chip after the text, with the emoji and how many went ("2 of 7" when some stayed), and "taken back". Click a bubble to open the message in its chat, or the chat's name to open the chat. Older entries load as you reach the end.

The filter button in the feed's header picks what to show, **Deleted**, **Edited**, **Transcripts** and **Reactions taken back**, and the period: **Last 24 hours**, **Last 7 days**, **Last 30 days** or **All time**. **Reactions taken back** stays unticked until you tick it, because reactions come and go far more often than the rest and would bury them. The browser remembers the kinds, and the period of the feed for every chat. With nothing ticked, nothing loads. When few entries match, the feed stops loading by itself after three pages that add nothing, and **Load older** carries on. [No-download logins](access.md#no-download-logins) see no transcripts.

To see what changed in one chat, open **More actions** in the chat header and choose **What changed in this chat**, under **Edited messages**. On a phone, use the **What changed in this chat** row of the chat's info panel. The feed opens with the chat as a pressed chip under its header and lists only that chat's changes, with the same kinds, over **All time**. A period you pick there holds while the chat's feed is open. It is not remembered, and it does not change the period of the feed for every chat. For a channel or group that more than one account holds, it lists what any of those accounts captured, each change once, the same entries the feed for every chat shows for it. A private chat lists only the conversation of the account you opened it from. The chip's cross widens the feed back to every chat. The **Deleted messages** and **Edited messages** rows of the info panel and of **More actions** keep opening the chat's own **Deleted only** and **Edited only** modes, which show each message in the chat around it and let the search narrow them; **What changed in this chat** is the way to the feed. The sidebar button and the main menu always open it for every chat. The dot and the main menu's count clear only when you read the feed for every chat.

=== "Desktop"

    ![What changed in the chat's place, with deletions, an edit and transcripts](../images/screenshots/what-changed-desktop.png)

=== "Phone"

    ![What changed as a page on a phone](../images/screenshots/what-changed-mobile.png){ width="300" }

Deletions appear here only when the archive learns about them: the listener runs with `LISTEN_DELETIONS=true` or the backup runs with `SYNC_DELETIONS_EDITS=true`. Both are off by default. With `DELETION_MODE=hard` a deleted row is removed instead of kept.

## Export a chat

**Export chat**, in the chat header's **More actions** menu, downloads the open chat. On a phone it is in the info panel. Pick the format first: **JSON (data)** for scripts and other tools, or **HTML page (opens offline)** for reading in a browser. **From** reads "First message" and **To** reads "Today" until you click one and pick a day in the calendar; the cross beside a day clears it. Both days are included. The file downloads in place.

![The Export chat dialog with HTML chosen: the media types to copy (Files left off), the size limit for skipped files, the switch that plays media inside the page, and the From and To days](../images/screenshots/export-desktop.png)

The JSON file is named `<title>_export.json`. It holds the chat, the filters you used and the messages. Messages deleted in Telegram are included and marked with `is_deleted` and `deleted_at`, and each message carries its `edit_date`, its media under `media` and, under `versions`, every earlier text and media the archive kept, and under `reaction_history` every state of its reactions the archive saw. Media is listed by name, type and size, so each transcript points at a media in the file. The fields are in [Export](../reference/api.md#export). It holds no media files.

### Export as HTML

The HTML export is a ZIP named `<title>_export.zip`. Unzip it and open `index.html` in its `ChatExport_<title>` folder. It needs no server and no network, and the pages carry no JavaScript. The folder looks like a Telegram Desktop export: the messages are in `messages.html`, `messages2.html` and so on, and each media type has its own folder. `index.html` shows the chat, the days you picked, when the export was made, the media options, how many files were left out and why, and a link to each page with its first and last day.

Pages show messages the way the viewer does: formatting, replies that link to the message they answer, forwards, reactions, polls, locations and contacts. Messages deleted in Telegram stay, marked with the day the archive saw them go. An edited message is marked as edited, with its earlier versions behind **Earlier versions**. Transcripts appear under their voice or video message. A page ends after 1000 messages, or after 40 players so a phone can still play them.

With HTML chosen, the dialog has three more settings:

- **Media.** The types to copy into the ZIP: **Photos**, **Videos**, **Voice messages**, **Video messages**, **GIFs**, **Stickers** and **Files**. All but **Files** start ticked, because files are usually where most of the space goes. With nothing ticked, the pages hold text only.
- **Skip files larger than** a number of MB, from 1 to 3900. It starts at 50 and applies to each file.
- **Play media inside the page.** On, videos, GIFs, voice messages and audio play in the page, and a link to each file sits beside its player. Off, each of them is a card with its name, length and size that links to the file, as Telegram Desktop exports it. It starts on.

A file that is not in the ZIP keeps its card, without a link, and says why: "Not included in this export" for a type you did not tick, "Larger than the N MB limit of this export", "Not downloaded to the archive" for media the backup never downloaded, or "Missing from the archive's storage" when the file is gone from disk. Animated `.tgs` stickers show as a card, because browsers cannot play them. A reply to a message the export does not hold says "In reply to a message outside this export".

A large chat with media makes a large ZIP. It is built while it downloads, so the download shows no total size.

[No-download logins](access.md#no-download-logins) cannot export, so their **More actions** menu has no **Export chat**. The button shows only when the chat has deleted or edited messages to list.

Without the viewer, [`telegram-archive export-chat`](../reference/cli.md#export-chat) writes the same JSON file or the same ZIP from the command line.

## Main menu

The three lines at the top of the sidebar open the main menu. It names the signed-in login and its role (Owner for the master login, Viewer, or Shared link), with "downloads off" for a [no-download login](access.md#no-download-logins). Then come **What changed**, **Statistics**, **Theme** (see [Themes and wallpaper](themes.md)), **Language**, **Notifications** (see [Live updates and notifications](live-updates.md)), and for the master login **Archive status** and **Admin settings**. **Log out** ends the menu. On a phone the menu is a bottom sheet. The arrow keys move between its rows and <kbd>Esc</kbd> closes it.

**Language** lists the reviewed interface languages: Arabic, Spanish, Simplified Chinese and Traditional Chinese. Arabic lays the interface out right to left, and the pane resize handles and arrow keys follow the mirrored sides. On the first visit the browser's preferred language is used when it is available, and English is the fallback. A chosen language is remembered in the browser, and **System language** returns to the browser default. Dates and numbers follow the selected language through `Intl`. The text of the archive itself, its messages, chat and folder titles, file names and search snippets, is never translated; only interface strings are.

![The main menu](../images/screenshots/main-menu-desktop.png){ width="480" }

## Statistics

**Statistics**, in the main menu, shows the number of chats, messages and media files and when the numbers were calculated, as Telegram's Storage Usage lists its figures. Counts show every digit, and sizes read in KB, MB and GB. For the master login the last row is **Disk use**, the media and the database together, and it opens the Disk use section of Archive status. Other logins read **Media on disk** there instead. A login restricted to some chats reads "For the chats you can see." Before the numbers are first calculated, the page says so.

=== "Desktop"

    ![Statistics in the main menu, with the disk use row](../images/screenshots/stats.png){ width="480" }

=== "Phone"

    ![Statistics as a bottom sheet on a phone](../images/screenshots/stats-mobile.png){ width="300" }

The numbers are cached. These recalculate them:

- The viewer, once a day at `STATS_CALCULATION_HOUR` in `VIEWER_TIMEZONE`. The default hour is 3.
- The viewer, once at startup, if the numbers were never calculated.
- The backup, after each run.
- The master login, on request, through `POST /api/stats/refresh`.

Logins restricted to some chats see counts for their own chats only. The message, media and size figures in a chat's info panel are cached for 60 seconds.

`SHOW_STATS=false` hides the Statistics row. The statistics API still answers.

!!! note "Setting the stats hour under Docker"
    The stock `docker-compose.yml` does not pass `STATS_CALCULATION_HOUR` to the viewer. Add it to the viewer's `environment:` block. See [Environment variables](../reference/environment-variables.md).

### Archive status

The master login has **Archive status** in the main menu. It opens with one line: "Nothing needs attention", or the problem, for example "The last backup did not finish". "A listener is not running" means a listener started and then stopped without shutting down, as when the backup container is killed or crashes. A listener stopped on purpose reads Off and is not a problem here. A second line says what runs now, for example "Backup idle · transcripts off". Something switched off is a choice, not a fault, so it never turns the first line amber. Then:

| Section | Shows |
|---------|-------|
| Backup | when the last run started, and whether one is running now |
| Live sync | one row per Telegram account: on since when, or off. See [Listener](../configuration/listener.md). |
| Media | files downloaded, and when there are any, files waiting, files given up after retries, and files skipped by settings |
| Transcription | Voice transcripts: off, no server set (with a link to set one up), server not found yet, or the server's name and version |
| Disk use | the database (SQLite or PostgreSQL) and its size, the media on disk, and the total on disk |
| Statistics | when they were last calculated |

![Archive status in the main menu](../images/screenshots/archive-status.png){ width="480" }

## On a phone

Below 768 px wide, the layout changes:

- The sidebar hides once a chat is open, and the chat takes the full width.
- A back button in the chat header returns to the chat list (or, in a forum topic, to the topic list).
- The phone's Back button closes the view on top, one at a time: a dialog, a photo, the message actions, menus, the gallery, the info panel, a search in the chat, a topic, the chat, then a search of the chat list. A chat opened from search results returns to the results. A topic returns to its forum's topic list. With nothing open, Back leaves the viewer. The browser's Back button does the same on a computer. In Chrome and other Chromium browsers, the first Back after a shared link opens still leaves the viewer, until you tap or click the page. Two Back presses in very quick succession can also leave the viewer while views are open.
- The info panel covers the whole screen.
- A long press opens the same message actions as the desktop right-click, as a bottom sheet.
- Header buttons get 44 px touch targets, and the menus and dialogs open as bottom sheets.
- The main menu adds an **Install app** row that opens the browser's install prompt, or shows the **Share -> Add to Home Screen** hint when the browser does not offer one.
- The resize handles are hidden.

=== "Chat list"

    ![The chat list on a phone](../images/screenshots/chat-list-mobile.png){ width="300" }

=== "Chat"

    ![A group chat on a phone](../images/screenshots/chat-mobile.png){ width="300" }

=== "Telegram Night"

    ![The same group chat on a phone in Telegram Night](../images/screenshots/chat-mobile-dark.png){ width="300" }

## Install as an app

Browsers that support it can install the viewer as an app. It then opens in its own window without the browser toolbar.

It does not work offline. The app needs the viewer to be reachable, as the web page does.

After you upgrade the viewer, reload any open tabs or app windows. An open page keeps using the old version until it reloads.

## Keyboard

| Key | Where | Does |
|-----|-------|------|
| <kbd>Esc</kbd> | search field | clears the field, then leaves it |
| <kbd>Esc</kbd> | info panel, lightbox, message actions, edit history, the peek at an edit, Jump to date, sender details, What changed, main menu, More actions, dialogs | closes it |
| <kbd>Ctrl</kbd>/<kbd>Cmd</kbd>+<kbd>F</kbd> | open chat, nothing over it | opens the search in the chat. With no chat open, or with What changed in its place, the browser's find stays |
| <kbd>Alt</kbd>+<kbd>Up</kbd> <kbd>Down</kbd> | open chat, nothing over it, outside a field | opens the previous or next chat in the list |
| <kbd>+</kbd> <kbd>−</kbd> <kbd>0</kbd> | lightbox picture | zooms in, out, or back to 100% |
| <kbd>Up</kbd> <kbd>Down</kbd> | main menu, More actions | moves between rows |
| <kbd>Up</kbd> <kbd>Down</kbd> | search results | moves between chats and messages |
| <kbd>Up</kbd> <kbd>Down</kbd> | open info panel | selects the previous or next message |
| <kbd>Left</kbd> <kbd>Right</kbd> | lightbox | previous or next item |
| arrow keys | Jump to date | moves between days |
| <kbd>Page Up</kbd> <kbd>Page Down</kbd> | Jump to date | the previous or next month |
| <kbd>Left</kbd> <kbd>Right</kbd> | focused resize handle | resizes the pane by 16 px |
| <kbd>Enter</kbd> | search results | opens the highlighted result |
| <kbd>Enter</kbd> <kbd>Space</kbd> | spoiler, round video | reveals the spoiler, toggles the sound |
| <kbd>Tab</kbd> | Jump to date, sender details, edit history on a phone, lightbox | stays inside the dialog |

"Nothing over it" means no lightbox, menu or dialog is open, and no info panel lies over the chat. Below 1024 px an open info panel lies over the chat, so these two shortcuts wait until you close it.

There are no single-letter shortcuts such as `j` and `k`.
