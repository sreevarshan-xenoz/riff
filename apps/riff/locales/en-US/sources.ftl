### Music sources other than YouTube Music: their Settings and the shelf in search results.

sources-title = Music sources
sources-note = Songs from places other than YouTube Music. What they find shows under “From your sources” in search results, and plays in the same player. A source that needs something set up says what.
sources-shelf = From your sources
sources-searching = Searching your sources…
sources-search-late = { $source } didn't answer in time.
sources-search-partial =
    { $count ->
        [one] Some { $source } results are missing: one place didn't answer.
       *[other] Some { $source } results are missing: { $count } places didn't answer.
    }

# Names, where a brand's own name isn't used.
sources-name-local = Music folders
sources-name-podcast = Podcasts
sources-name-radio = Live radio
sources-name-links = Other sites (yt-dlp)

sources-about-local = Music files in folders on this computer
sources-about-subsonic = Your Subsonic or Navidrome server
sources-about-jellyfin = Your Jellyfin server
sources-about-audius = Independent artists on Audius
sources-about-jamendo = Free music on Jamendo, with your own client id
sources-about-archive = Recordings in the Internet Archive
sources-about-ccmixter = Remixes and samples shared on ccMixter
sources-about-soundcloud = SoundCloud, through yt-dlp
sources-about-podcast = Podcasts from the Apple Podcasts directory
sources-about-radio = Live radio stations from the Radio Browser directory
sources-about-bandcamp = Bandcamp pages, through yt-dlp: paste a link in search
sources-about-links = Pages of other sites that yt-dlp reads

sources-ready = Ready
sources-not-ready = Not ready: { $reason }
sources-why-off = turned off
sources-why-proxy = this source doesn't use Riff's proxy yet; set the proxy to the system's to use it
sources-why-folders = add a music folder
sources-why-server = enter the server's address and login
sources-why-client-id = enter a Jamendo client id
sources-why-ytdlp = needs yt-dlp, which isn't installed

sources-server-address = Server address
sources-server-user = User name
sources-server-password = Password
sources-server-token = Access token
sources-jellyfin-user = User id (optional)
sources-jamendo-id = Client id
sources-secret-saved = Saved. Leave empty to keep it.
sources-forget = Forget
sources-save-failed = The settings of the music sources couldn't be saved: { $error }

sources-add-folder = Add a folder
sources-add-folder-desc = Its songs are found in the background, and again each time Riff starts
sources-choose = Choose…
sources-remove = Remove
sources-folder-scanning = Looking for songs…
sources-folder-songs =
    { $count ->
        [one] { $count } song
       *[other] { $count } songs
    }
sources-folder-failed = This folder can't be read
