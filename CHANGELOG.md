# What's new in Segno

<!--
How this file is used:
- Segno shows the newest entries in a "What's new" window the first time it opens after an
  update, and the whole list under Settings > Updates > What's new.
- A published GitHub release uses the section for its version as the release notes.
Each version starts with "## <version>" (the same as in Cargo.toml). Inside, use
"### New", "### Better" or "### Fixed", with one "- " line per change. Keep lines short.
-->

## 1.1.24

### Fixed
- Lyrics files saved as UTF-16 show up now.
- Earlier and Later no longer rewrite your own .lrc file. The new timing is kept separately, and if you edit the file, your edit wins. (Thanks, Oussama Elgoumri.)

## 1.1.23

### New
- An equalizer. Press the sliders button beside the moon in the player bar: pick a preset (Bass boost, Vocal, Rock and more) or make your own with ten sliders. You hear every change the moment you make it, and boosting never distorts.

### Fixed
- WAV and AIFF files play now. They were skipped.

## 1.1.22

### New
- Search has two tabs: YouTube Music, for songs with their real names and covers, and YouTube, for every video. Segno remembers the one you used last. If YouTube Music doesn't work where you live, one press searches YouTube instead.

### Better
- Lyrics now come from YouTube Music first, timed for the song itself, with LRCLIB and NetEase as backups. Many more songs have timed lyrics, Arabic songs too.
- Lyrics light up right when a line is sung, not a moment early.
- Songs from Spotify play the official song from YouTube Music when there is one, so no music video intros.

## 1.1.21

### Better
- Music keeps playing smoothly when your computer is busy. Segno now gets songs ready a few seconds ahead, and asks Windows to give its sound priority.
- Songs from YouTube and Spotify start playing while they're still downloading, instead of after.

## 1.1.20

### New
- Sleep timer: press the moon next to the queue button and pick 15, 30 or 45 minutes, an hour, or the end of the song. The music fades out gently, then stops.
- Discord status: while the Discord app is open, your friends see what you're playing, with the cover and a time bar. Turn it off in Settings, under Playback.

### Better
- The lyrics' Timing arrows and "Wrong lyrics?" have their own row above the lyrics, so a line is never in the way of pressing them.

## 1.1.19

### Better
- Songs from YouTube start sooner. The downloader now keeps what it learns about YouTube instead of working it out again for every song.
- YouTube search is much faster. Segno asks YouTube directly instead of starting the downloader for every search.

## 1.1.18

### New
- Wrong song? Pick another. Songs from Spotify play a YouTube video Segno finds; if it's the wrong one, open the song's menu (···) and pick the right one from YouTube's results. The one with the same length as on Spotify is marked, and Segno remembers your pick.

### Better
- Segno's first guess for Spotify songs skips live versions, covers, sped-up and slowed edits, karaoke and remixes, unless the song itself is one.

## 1.1.17

### New
- Lyrics timing: point at the lyrics and use the arrows next to "Timing" to show them earlier or later, half a second a click. Segno remembers it for that song.

### Better
- LRCLIB, the lyrics site, is often busy. Segno now waits and asks again up to four times per request, keeps trying by itself (sooner at first, then less often), and says when the site is busy instead of blaming your internet.
- While you're looking at lyrics, the next song's lyrics are fetched ahead, so they're ready when it starts.

### Fixed
- Pasting a Spotify profile on the import page now says clearly that Spotify doesn't show a profile's playlists to apps, and to paste the playlists' links instead.

## 1.1.16

### New
- Found lyrics are saved as .lrc files next to your songs, so they work offline and in other players. Turn it off in Settings > Playback.
- "Wrong lyrics?": point at the lyrics and click it in the corner. Segno forgets them and looks for others.

### Fixed
- Japanese, Chinese, Korean, Thai, Hindi and other languages showed as boxes. Segno now uses Windows' own fonts for them, loaded only when a song needs them.
- Lyrics are found more often: the exact search tries the plain song name too ("Song" for "Song (feat. X)") and only the first artist, and track numbers in titles ("01 Song") are ignored.
- Songs an older version couldn't find lyrics for are looked up again.

## 1.1.15

### New
- Import playlists. The "+" next to Playlists now offers New playlist or Import playlists.
- Paste one link or many at once: playlists from Spotify, YouTube, YouTube Music, SoundCloud, Bandcamp and more.
- Paste your YouTube channel or Spotify profile to see all its public playlists, then tick the ones you want.
- Liked Songs and private playlists from Spotify: in the Spotify app, open one, press Ctrl+A then Ctrl+C, and paste.
- The page shows where to find the link on each site.

## 1.1.14

### Better
- Lyrics show up the first time far more often. When LRCLIB doesn't have a song yet it goes looking for it, so Segno asks once more a few seconds later instead of saying "not found".
- A busy moment on the lyrics site or a short drop in your connection no longer ends the search. Segno waits a second and asks again.

## 1.1.13

### New
- "Try again" on lyrics that weren't found or couldn't load.
- Plain lyrics: when a song has no timed lyrics, the words still show (they just don't follow along).
- Slowed and sped-up versions get the original song's timed lyrics, stretched to fit.

### Better
- Lyrics are found for many more songs, especially from YouTube: titles in two languages split by "|", "Song - Artist" as well as "Artist - Song", several artists joined with "x", "&" or "و", and channels that aren't the artist.

## 1.1.12

### New
- Synced lyrics. Press the lyrics button on Now Playing or full screen: the line being sung lights up and the rest scroll by. Click a line to jump there, or scroll to look ahead. Arabic and Hebrew lyrics read right to left.
- Lyrics come free from lrclib.net, found by song and artist name, and are saved on your computer. Have your own? Put a .lrc file with the same name next to the song.
- Turn it off in Settings > Playback and Segno sends nothing.

## 1.1.11

### Fixed
- Square covers from SoundCloud, Bandcamp and other sites were stretched in playlists, the queue, search and Downloads. They show whole now, without stretching.

## 1.1.10

### Fixed
- Two songs from direct links with the same file name (like ".../album-a/song.mp3" and ".../album-b/song.mp3") were treated as one song. Each link is its own song now.
- Queueing more than 300 downloads could lose the oldest ones still waiting when Segno closed. Every unfinished download is kept now.
- Adding, changing or removing a cover picture (cover.jpg, folder.png…) in a song's folder now updates its art right away.
- "Go to artist" on a song with no artist opens the Unknown artist page instead of nothing.

## 1.1.9

### Fixed
- Segno could close right after opening if an artist's name had certain letters in it (like a special "K" before "feat."). Those names work now and go under the right artist.
- Two different songs from the same site could share one saved file, so playing one gave you the other.
- Finishing or stopping one download could delete the half-done file of another download.
- Songs named like a Windows device ("CON", "COM4", "LPT9"…) couldn't be saved. They get a "_" added now.

## 1.1.8

### New
- A new logo: a pink record with a play mark and two lines of shine. It's the app icon, the taskbar icon and the logo inside Segno.
- At small sizes (the taskbar tray), a simpler version keeps the icon sharp.

## 1.1.7

### New
- Drag playlists in the sidebar to put them in the order you want.
- Settings has sections now (Library, Playback, Downloads, Updates, Shortcuts, About), and About shows who made Segno, the source code and how to get in touch.
- An empty playlist or Loved songs page lets you search your library and add songs right there.

### Better
- The bars next to the playing song move while it plays and stop when you pause, everywhere they show up.
- Now Playing and full screen fade between songs: the cover, the record label, the title and the background.
- The sidebar highlight moves faster, and icons react a little when you point at them.
- Renaming a playlist happens right where the name is, and new playlists get a nicer picture.
- More room between albums and artists, so the hover doesn't touch the row below.
- "For you" is hidden for now, until it can suggest songs well.

### Fixed
- The Loved songs picture now has round corners at the bottom too.

## 1.1.6

### New
- The queue is split into groups so you can see what plays next: "Added by you", then the rest of what you pressed play on ("From Road Trip Mix"), then "From your library".
- The sound fades out when you pause and fades back in when you play. Skipping, seeking and the volume slider are smooth too, with no clicks.

### Better
- "Add to queue" puts the song right after the current one and the others you added, not at the very end behind a whole album.
- Animations across the app: rows slide in when a page opens, menus grow from where you click, the sidebar highlight glides between pages, and the song in the player bar changes with a fade.
- Queue rows glide to their new spot when songs are added, removed or played, and new songs fade in.
- Every button gives a little press when you click it.

## 1.1.5

### New
- Dragging a song now lifts the row itself out of the list. It follows your mouse and the other songs slide apart to make room.
- Drag a song over the queue and it flies across and lines up there. Drop it exactly where you want it to play.
- Drag songs from the queue into a playlist, at any spot.

### Better
- While you hold a song, the mouse wheel still scrolls, and holding it near the top or bottom of a list scrolls too. This works in Songs and playlists now, not only the queue.
- Dropped songs glide into their new place. Let go somewhere that doesn't take songs and it flies back.

## 1.1.4

### New
- A "What's new" window shows what changed the first time you open Segno after an update. It's also in Settings, under Updates.

### Better
- If you close Segno or shut down your computer without pressing "Restart now", the update installs the next time you open Segno.
- Installing an update is safer: the new version is copied in first, then swapped in at once.

## 1.1.3

### Better
- Full screen no longer flickers: the window fills the screen without switching the display mode, with a quick fade.
- In full screen, the record and song title glide to the middle when the controls hide.
- The queue slides in from the right everywhere it opens.
- Segno looks for updates every 3 hours instead of once a day.

## 1.1.2

### New
- Before your first download, Segno asks you to only download music you're allowed to.

## 1.1.1

### New
- Saved playlists play online right away. Download one song from its row, or all of them with the Download button on the playlist.
- Downloaded songs take their own place in the playlist, so a playlist can mix online and downloaded songs.
- Songs that play online work in the queue, Play next and Add to playlist, and stay in the queue after a restart.

## 1.1.0

### New
- Paste links from SoundCloud, Bandcamp and the other sites yt-dlp supports, not just YouTube.
- Spotify links work too: Segno finds each song on YouTube.
- Save a pasted playlist to your sidebar, with its own cover.
- Pick your own picture for any playlist.
- For you: new songs based on what you play.
- Now Playing has a spinning record and a full-screen view (F11).
- Up next is fully editable: drag to reorder, remove songs, and add songs from your library with +.

### Better
- The Downloads list is kept after a restart, and unfinished downloads carry on.
- Song rows no longer show the drag handle.

### Fixed
- The play button on album and artist cards no longer flickers.

## 1.0.1

### Better
- A polished look across the whole app.

## 1.0.0

### New
- The first release of Segno.
