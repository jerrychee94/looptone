//! What only the iPhone app needs.

use looptone_server::{new_token, Config, Error, Source};
use objc2_avf_audio::{AVAudioSession, AVAudioSessionCategoryPlayback};
use tauri::{AppHandle, Manager};

/// Mark the app as a music player. Without it iOS silences Web Audio, which all of Looptone's sound
/// goes through, a few seconds after the phone is locked. It needs "audio" in Info.ios.plist too.
pub fn play_when_locked() {
    // SAFETY: plain calls on the app's one audio session, with a constant of the system.
    let marked = unsafe {
        let session = AVAudioSession::sharedInstance();
        AVAudioSessionCategoryPlayback
            .map_or(Ok(()), |playback| session.setCategory_error(playback))
            .and_then(|()| session.setActive_error(true))
    };
    if let Err(e) = marked {
        eprintln!("Looptone: the music will stop when the phone is locked: {e}");
    }
}

/// The server's settings on this iPhone. The error is a message for the user.
pub fn config(app: &AppHandle) -> Result<Config, String> {
    let folders = app.path();
    Ok(Config {
        data_dir: folders.app_data_dir().map_err(|e| e.to_string())?,
        ui_dir: folders.resource_dir().map_err(|e| e.to_string())?.join("ui"),
        // Any app on the phone can connect to 127.0.0.1.
        token: Some(new_token()),
        // iOS lets no app start another program.
        yt_dlp: Source::Given(Box::pin(async {
            Err(Error::failed("yt-dlp can't run on an iPhone"))
        })),
        version: app.package_info().version.to_string(),
    })
}
