mod common;
use common::TestServer;
#[path = "android_pairing/download.rs"]
mod download;
#[path = "android_pairing/editor.rs"]
mod editor;
#[path = "android_pairing/handoff_timing.rs"]
mod handoff_timing;

#[cfg(windows)]
#[path = "android_pairing/handoff_failure.rs"]
mod handoff_failure;
#[cfg(windows)]
#[path = "common/handoff_replay.rs"]
mod handoff_replay;
#[cfg(windows)]
#[path = "android_pairing/metro.rs"]
mod metro;

#[cfg(windows)]
struct WindowsPeer {
    process: std::process::Child,
    _profile: tempfile::TempDir,
    connection: dagaz_windows::ServerConnection,
}

#[cfg(windows)]
impl Drop for WindowsPeer {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn fixture_tone(server: &TestServer, path: &std::path::Path, filter: &str, codec: &str) {
    assert!(
        std::process::Command::new(&server.config.ffmpeg_path)
            .args([
                "-nostdin", "-v", "error", "-f", "lavfi", "-i", filter, "-c:a", codec
            ])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

async fn expire_library_and_delete_track(
    server: &TestServer,
    track: uuid::Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let response = server
        .http
        .delete(format!("{}/api/v1/tracks/{track}", server.url))
        .bearer_auth(&server.token)
        .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
        .json(&dagaz_protocol::RevisionRequest {
            expected_revision: 1,
        })
        .send()
        .await?
        .error_for_status()?;
    if response.status() != 204 {
        return Err("Fixture track deletion must return HTTP 204".into());
    }
    let mut tx = server.db.begin().await?;
    let expired = sqlx::query("UPDATE download_manifests SET expires_at=0")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if expired < 2 {
        return Err("Expected completed album and playlist manifests".into());
    }
    sqlx::query("UPDATE server_meta SET value=CAST((SELECT MAX(sequence) FROM changes) AS TEXT) WHERE key='sync_floor'")
        .execute(&mut *tx).await?;
    tx.commit().await?;
    println!(
        "Retention fixture deleted the track through a second client and expired the prepared manifests and sync cursor"
    );
    Ok(())
}

async fn delete_fixture_playlist(
    server: &TestServer,
    playlist: uuid::Uuid,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let url = format!("{}/api/v1/playlists/{playlist}", server.url);
    let current: dagaz_protocol::Playlist = server
        .http
        .get(&url)
        .bearer_auth(&server.token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let response = server
        .http
        .delete(url)
        .bearer_auth(&server.token)
        .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
        .json(&dagaz_protocol::RevisionRequest {
            expected_revision: current.revision,
        })
        .send()
        .await?
        .error_for_status()?;
    if response.status() != 204 {
        return Err("Fixture playlist deletion must return HTTP 204".into());
    }
    println!("Retention fixture deleted the playlist through a second client");
    Ok(())
}

#[tokio::test]
#[ignore = "live Android fixture; driven by apps/android/run-device.ps1 -Phase RealServer"]
async fn android_pairing_fixture() {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let directory = std::path::PathBuf::from(
        std::env::var_os("DAGAZ_ANDROID_FIXTURE_DIR").expect("fixture directory required"),
    )
    .canonicalize()
    .unwrap();
    assert!(directory.starts_with(workspace.join(".superpowers")));
    let ready = directory.join("android-fixture.json");
    let finished = directory.join("android-fixture.finished");
    let resume_file = directory.join("android-download.resume");
    let retention_file = directory.join("android-retention.apply");
    let retention = std::env::var_os("DAGAZ_ANDROID_LIBRARY_RETENTION").is_some();
    let download_recovery = std::env::var_os("DAGAZ_ANDROID_DOWNLOAD_RECOVERY").is_some();
    if retention && retention_file.exists() {
        std::fs::remove_file(&retention_file).unwrap();
    }
    if download_recovery && resume_file.exists() {
        std::fs::remove_file(&resume_file).unwrap();
    }
    if ready.exists() {
        std::fs::remove_file(&ready).unwrap();
    }
    if finished.exists() {
        std::fs::remove_file(&finished).unwrap();
    }
    let mut server = TestServer::spawn().await;
    let metro_mode = std::env::var("DAGAZ_ANDROID_METRO").ok();
    let timing = (metro_mode.is_none()
        && std::env::var_os("DAGAZ_CROSS_DEVICE_WINDOWS_EXE").is_some())
    .then(handoff_timing::HandoffTiming::default);
    #[cfg(windows)]
    let fault = (metro_mode.as_deref() == Some("handoff-failure"))
        .then(handoff_failure::HandoffFailure::default);
    #[cfg(windows)]
    let replay = (metro_mode.as_deref() == Some("handoff-replay"))
        .then(handoff_replay::HandoffReplay::default);
    let cross_editor = std::env::var_os("DAGAZ_ANDROID_CROSS_EDITOR")
        .is_some()
        .then(editor::CrossEditor::default);
    if let Some(editor) = &cross_editor {
        server.restart_with_router(|app| editor.wrap(app)).await;
    } else if let Some(timing) = &timing {
        server.restart_with_router(|app| timing.wrap(app)).await;
    } else if matches!(
        metro_mode.as_deref(),
        Some("handoff-failure" | "handoff-replay")
    ) {
        #[cfg(windows)]
        server
            .restart_with_router(|app| {
                if let Some(fault) = &fault {
                    fault.wrap(app)
                } else {
                    replay.as_ref().unwrap().wrap(app)
                }
            })
            .await;
        #[cfg(not(windows))]
        panic!("Handoff failure fixture requires Windows");
    } else {
        server.restart().await;
    }
    let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
    let mut settings = serde_json::json!({"url":server.url,"code":code});
    #[cfg(windows)]
    if fault.is_some() {
        settings["observer_code"] =
            serde_json::json!(dagaz_server::new_pairing_code(&server.db).await.unwrap());
    }
    let wifi_metro = metro_mode.as_deref() == Some("wifi");
    let stream_recovery = metro_mode.as_deref() == Some("stream");
    #[cfg(windows)]
    let peer = if let Some(exe) = std::env::var_os("DAGAZ_CROSS_DEVICE_WINDOWS_EXE") {
        let code = dagaz_server::new_pairing_code(&server.db).await.unwrap();
        let address = if let Some(fault) = &fault {
            let upstream = server.url.strip_prefix("http://").unwrap().parse().unwrap();
            let (address, link) = metro::phone_link(upstream, false).await;
            fault.windows_link.set(link).unwrap();
            format!("http://{address}")
        } else {
            server.url.clone()
        };
        let windows = dagaz_windows::ServerConnection::pair(
            address.parse().unwrap(),
            &code,
            "Windows cross-device fixture",
        )
        .await
        .unwrap();
        let profile = tempfile::tempdir().unwrap();
        windows.save(&profile.path().join("Dagaz")).unwrap();
        let process = std::process::Command::new(exe)
            .env("LOCALAPPDATA", profile.path())
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        settings["windows_device_id"] = serde_json::json!(windows.device_id());
        Some(WindowsPeer {
            process,
            _profile: profile,
            connection: windows,
        })
    } else {
        None
    };
    if std::env::var_os("DAGAZ_ANDROID_MEDIA").is_some() {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("tone.wav");
        let duration = if wifi_metro {
            120
        } else if stream_recovery {
            75
        } else {
            30
        };
        fixture_tone(
            &server,
            &path,
            &format!("sine=frequency=440:sample_rate=22050:duration={duration}"),
            "pcm_s16le",
        );
        use lofty::{
            file::{AudioFile, TaggedFileExt},
            tag::{Accessor, Tag, TagType},
        };
        let mut tagged = lofty::read_from_path(&path).unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_album("Dagaz offline fixture".into());
        let cover = std::fs::read(workspace.join("fixtures/artwork/cover.png")).unwrap();
        let mut picture =
            lofty::picture::Picture::from_reader(&mut std::io::Cursor::new(cover)).unwrap();
        picture.set_pic_type(lofty::picture::PictureType::CoverFront);
        tag.push_picture(picture);
        tagged.insert_tag(tag);
        tagged
            .save_to_path(&path, lofty::config::WriteOptions::default())
            .unwrap();
        let track =
            common::audio::import_bytes(&server, "tone.wav", std::fs::read(path).unwrap()).await;
        let alias = if wifi_metro {
            let path = audio.path().join("windows.mp3");
            fixture_tone(
                &server,
                &path,
                "sine=frequency=660:sample_rate=44100:duration=120",
                "libmp3lame",
            );
            common::audio::import_bytes(&server, "windows.mp3", std::fs::read(path).unwrap()).await
        } else {
            common::audio::import(&server, "profiles/low.mp3").await
        };
        for id in [track.id, alias.id] {
            let jobs: Vec<String> =
                sqlx::query_scalar("SELECT job_id FROM quality_jobs WHERE track_id=?")
                    .bind(id.to_string())
                    .fetch_all(&server.db)
                    .await
                    .unwrap();
            for job in jobs {
                assert!(matches!(
                    common::audio::finished(&server, job.parse().unwrap())
                        .await
                        .status,
                    dagaz_protocol::JobStatus::Succeeded
                ));
            }
        }
        settings["track_id"] = serde_json::json!(track.id);
        settings["alias_track_id"] = serde_json::json!(alias.id);
        settings["album_id"] = serde_json::json!(track.album_id.unwrap());
        let response = server
            .http
            .post(format!("{}/api/v1/playlists", server.url))
            .bearer_auth(&server.token)
            .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
            .json(&serde_json::json!({"name":"Offline fixture"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        let playlist: dagaz_protocol::Playlist = response.json().await.unwrap();
        let response=server.http.put(format!("{}/api/v1/playlists/{}/tracks",server.url,playlist.id)).bearer_auth(&server.token).header("Idempotency-Key",uuid::Uuid::new_v4().to_string()).json(&serde_json::json!({"expected_revision":1,"track_ids":[track.id,alias.id,track.id]})).send().await.unwrap();
        assert_eq!(response.status(), 200);
        settings["playlist_id"] = serde_json::json!(playlist.id);
    }
    let download = if download_recovery {
        let track = serde_json::from_value(settings["track_id"].clone()).unwrap();
        let probe = download::DownloadProbe::new(track, resume_file.clone());
        server.restart_with_router(|app| probe.wrap(app)).await;
        settings["url"] = serde_json::json!(server.url);
        settings["prefix_bytes"] = serde_json::json!(download::PREFIX_BYTES);
        Some(probe)
    } else {
        None
    };
    let result = {
        #[cfg(windows)]
        let metro = if metro_mode.is_some() && fault.is_none() && replay.is_none() {
            let link = if wifi_metro {
                None
            } else {
                let upstream = server.url.strip_prefix("http://").unwrap().parse().unwrap();
                let (address, link) = metro::phone_link(upstream, stream_recovery).await;
                settings["url"] = serde_json::json!(format!("http://{address}"));
                Some(link)
            };
            let phone_track = serde_json::from_value(settings["track_id"].clone()).unwrap();
            let other_track = serde_json::from_value(settings["alias_track_id"].clone()).unwrap();
            let server = &server;
            let peer = peer.as_ref();
            Some(async move {
                if stream_recovery {
                    let code = dagaz_server::new_pairing_code(&server.db).await?;
                    let observer = dagaz_windows::ServerConnection::pair(
                        server.url.parse()?,
                        &code,
                        "Stream recovery observer",
                    )
                    .await?;
                    metro::stream_recovery(&observer, link.unwrap(), phone_track).await
                } else {
                    let peer = peer.expect("Metro requires the Windows client");
                    metro::takeover(&peer.connection, link, phone_track, other_track).await
                }
            })
        } else {
            None
        };
        std::fs::write(&ready, settings.to_string()).unwrap();
        println!("Android fixture ready; secrets remain in the ignored fixture file");
        let completion = tokio::time::timeout(std::time::Duration::from_secs(180), async {
            loop {
                if finished.exists() {
                    break std::fs::read_to_string(&finished).unwrap();
                }
                if retention && let Ok(command) = std::fs::read_to_string(&retention_file) {
                    let result = match command.trim() {
                        "delete-track" => {
                            let id = serde_json::from_value(settings["track_id"].clone()).unwrap();
                            Some(expire_library_and_delete_track(&server, id).await)
                        }
                        "delete-playlist" => {
                            let id =
                                serde_json::from_value(settings["playlist_id"].clone()).unwrap();
                            Some(delete_fixture_playlist(&server, id).await)
                        }
                        _ => None,
                    };
                    if let Some(result) = result {
                        if let Err(error) = result {
                            eprintln!("Retention fixture mutation failed: {error}");
                            break "retention fixture mutation failed".to_owned();
                        }
                        std::fs::write(&retention_file, "done").unwrap();
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        });
        if let Some(editor) = &cross_editor {
            tokio::try_join!(
                async {
                    let result = completion.await.map_err(|error| error.to_string())?;
                    if result.trim() == "ok" {
                        Ok(result)
                    } else {
                        Err(result)
                    }
                },
                async { editor.run(&server).await.map_err(|error| error.to_string()) },
            )
            .map(|(result, ())| result)
        } else {
            #[cfg(windows)]
            {
                if let Some(replay) = &replay {
                    let track = serde_json::from_value(settings["track_id"].clone()).unwrap();
                    let peer = peer.as_ref().expect("Windows source process");
                    tokio::try_join!(
                        async { completion.await.map_err(|error| error.to_string()) },
                        async {
                            handoff_failure::replay(&peer.connection, track, replay)
                                .await
                                .map_err(|error| error.to_string())
                        },
                    )
                    .map(|(result, ())| result)
                } else if fault.is_some() {
                    let track = serde_json::from_value(settings["track_id"].clone()).unwrap();
                    let peer = peer.as_ref().expect("Windows source process");
                    tokio::try_join!(
                        async { completion.await.map_err(|error| error.to_string()) },
                        async {
                            handoff_failure::start_source(&peer.connection, track)
                                .await
                                .map_err(|error| error.to_string())
                        },
                    )
                    .map(|(result, ())| result)
                } else if let Some(metro) = metro {
                    tokio::select! {
                        result = completion => result.map_err(|error| error.to_string()),
                        result = metro => Err(result.expect_err("Metro link ended unexpectedly").to_string()),
                    }
                } else {
                    completion.await.map_err(|error| error.to_string())
                }
            }
            #[cfg(not(windows))]
            {
                completion.await.map_err(|error| error.to_string())
            }
        }
    };
    #[cfg(windows)]
    drop(peer);
    server.finish().await;
    std::fs::remove_file(&ready).unwrap();
    if download_recovery && resume_file.exists() {
        std::fs::remove_file(&resume_file).unwrap();
    }
    if retention && retention_file.exists() {
        std::fs::remove_file(&retention_file).unwrap();
    }
    assert_eq!(result.expect("Android fixture failed").trim(), "ok");
    if let Some(timing) = timing {
        timing.assert_positions();
    }
    if let Some(probe) = download {
        probe.assert_resumed();
    }
}
