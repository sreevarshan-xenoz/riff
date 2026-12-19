use std::{env, fs, io, net::TcpListener, process, thread, time::Duration};

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    assert!(args.iter().any(|arg| arg == "--ignore-config"));
    assert!(args.iter().any(|arg| arg == "--no-plugin-dirs"));
    assert!(args.iter().any(|arg| arg == "--skip-download"));
    let [separator, target] = &args[args.len() - 2..] else {
        unreachable!();
    };
    assert_eq!(separator, "--");
    let slug = match target.as_str() {
        "https://music.youtube.com/search?q=Night+%26+Day#songs" => "youtube-search",
        "scsearch4:Night & Day" | "scsearch5:Night & Day" => "soundcloud-search",
        "https://music.youtube.com/watch?v=aBcDeFgHi_1" => "youtube-track",
        "https://video.example/watch/track" => "generic-track",
        "https://video.example/watch/redirect" => "generic-redirect",
        "https://api.soundcloud.com/tracks/12345"
        | "https://soundcloud.com/artist/night-and-day" => "soundcloud-track",
        _ => target
            .strip_prefix("https://artist.bandcamp.com/track/")
            .unwrap(),
    };
    let exe = env::current_exe()?;

    match slug {
        "youtube-search" | "soundcloud-search" => {
            assert!(args.iter().any(|arg| arg == "--flat-playlist"));
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "--playlist-end" && matches!(pair[1].as_str(), "4" | "5")));
            println!("{}", fs::read_to_string(exe.with_extension(slug))?);
        }
        "song" | "no-stream" | "youtube-track" | "soundcloud-track" => {
            assert!(args.iter().any(|arg| arg == "--no-playlist"));
            println!("{}", fs::read_to_string(exe.with_extension(slug))?);
        }
        "generic-track" | "generic-redirect" => {
            assert!(args.windows(2).any(|pair| pair[0] == "--use-extractors"
                && pair[1].contains("-generic")
                && pair[1].contains("youtube.*|soundcloud.*|bandcamp.*")));
            println!("{}", fs::read_to_string(exe.with_extension(slug))?);
        }
        "family" => {
            // Like yt-dlp starting ffmpeg: a helper that outlives a killed parent.
            let mut helper_args = args.clone();
            if let Some(target) = helper_args.last_mut() {
                *target = "https://artist.bandcamp.com/track/slow".to_string();
            }
            process::Command::new(&exe).args(helper_args).spawn()?;
            thread::sleep(Duration::from_secs(30));
        }
        "excess" => print!("{}", "X".repeat(2 * 1024 * 1024)),
        "bad" => {
            eprintln!("private-extractor-output");
            process::exit(1);
        }
        "slow" => {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            fs::write(
                exe.with_extension("listener"),
                listener.local_addr()?.to_string(),
            )?;
            thread::sleep(Duration::from_secs(30));
            drop(listener);
        }
        _ => process::exit(2),
    }
    Ok(())
}
