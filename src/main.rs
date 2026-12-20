#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use std::{
    cell::Cell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use rodio::{Decoder, Source};
use slint::{Model, ToSharedString, winit_030::WinitWindowAccessor};

mod slint_types;
use slint_types::*;
mod config;
use config::Config;
mod logger;
mod spectrum;
use spectrum::{
    SPECTRUM_UPDATE_MS, SpectrumChunk, TapSource, default_spectrum, try_start_spectrum_worker,
};
fn is_system_light() -> bool {
    matches!(dark_light::detect(), Ok(dark_light::Mode::Light))
}

mod utils;

enum PlayerCommand {
    Play(SongInfo, TriggerSource),
    Pause,
    ChangeProgress(f32),
    PlayNext,
    PlayPrev,
    SwitchMode(PlayMode),
    RefreshSongList(PathBuf),
    SortSongList(SortKey, bool),
    LoadSongEditMetadata(SongInfo),
    UpdateSongMetadata(PathBuf, String, String, String, Option<PathBuf>, Option<PathBuf>),
    DeleteSong(PathBuf),
    SetLang(String),
    ChangeVolume(f32),
    SetShowSpectrum(bool),
}

fn apply_config_to_ui(ui: &MainWindow, cfg: &Config) {
    ui.set_current_page(cfg.current_page.clamp(0, 4));
    ui.set_sidebar_expanded(cfg.sidebar_expanded);

    let display = ui.global::<DisplayGlobal>();
    display.set_sort_key(cfg.sort_key);
    display.set_sort_ascending(cfg.sort_ascending);
    display.set_last_sort_key(cfg.sort_key);
    display.set_lang(cfg.lang.clone().into());
    display.set_about_info(utils::get_about_info());
    display.set_follow_system_theme(cfg.follow_system_theme);
    display.set_close_to_tray(cfg.close_to_tray);

    let playback = ui.global::<PlaybackGlobal>();
    playback.set_paused(true);
    playback.set_play_mode(cfg.play_mode);
    playback.set_volume(cfg.volume);
    playback.set_show_spectrum(cfg.show_spectrum);

    slint::select_bundled_translation(&cfg.lang)
        .unwrap_or_else(|_| panic!("failed to set language: {}", cfg.lang));
    if cfg.follow_system_theme {
        let is_light = is_system_light();
        ui.invoke_set_light_theme(is_light);
        log::info!(
            "system theme detected: {}",
            if is_light { "light" } else { "dark" }
        );
    } else {
        ui.invoke_set_light_theme(cfg.light_ui);
    }
}

fn clear_song_state(ui: &MainWindow) {
    let playback = ui.global::<PlaybackGlobal>();
    playback.set_progress(0.0);
    playback.set_duration(0.0);
    playback.set_spectrum(default_spectrum().as_slice().into());
    playback.set_waveform(Vec::new().as_slice().into());
    playback.set_paused(true);
    playback.set_dragging(false);
    playback.set_user_listening(false);

    let display = ui.global::<DisplayGlobal>();
    display.set_album_image(
        slint::Image::load_from_svg_data(include_bytes!("../ui/cover.svg"))
            .expect("failed to load default image"),
    );
    display.set_current_song(SongInfo {
        id: -1,
        song_path: "".into(),
        song_name: "No song".into(),
        singer: "unknown".into(),
        duration: "00:00".into(),
    });
    display.set_lyrics(Vec::new().as_slice().into());
    display.set_lyric_viewport_y(0.);
    display.set_song_list(Vec::new().as_slice().into());
}

fn rgba_to_slint_image(rgba: Vec<u8>, width: u32, height: u32) -> slint::Image {
    let mut buffer = slint::SharedPixelBuffer::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(&rgba);
    slint::Image::from_rgba8(buffer)
}

fn set_start_ui_state(ui: &MainWindow, cfg: &Config) -> Option<(SongInfo, f32, f32, bool)> {
    let display = ui.global::<DisplayGlobal>();
    let app_font = utils::get_default_font_family();
    display.set_app_font_family(app_font.into());
    let song_dir = cfg
        .current_song_path
        .as_ref()
        .and_then(|p| p.parent())
        .map(|p| p.to_path_buf());
    let song_list = match song_dir.as_ref() {
        Some(dir) => utils::read_song_list(dir, cfg.sort_key, cfg.sort_ascending),
        None => Vec::new(),
    };
    if song_list.is_empty() {
        log::warn!("song list is empty (no current_song_path directory), keeping saved config ...");
        apply_config_to_ui(ui, cfg);
        return None;
    }
    log::info!("loaded {} songs from directory: {:?}", song_list.len(), song_dir);
    apply_config_to_ui(ui, cfg);

    let playback = ui.global::<PlaybackGlobal>();
    playback.set_progress(cfg.progress);

    display.set_song_list(song_list.as_slice().into());
    display.set_gallery_viewport_y(cfg.gallery_viewport_y);
    let saved_path =
        cfg.current_song_path.as_ref().filter(|p| !p.as_os_str().is_empty() && p.exists());

    let cur_song_info = saved_path
        .and_then(|p| {
            utils::read_meta_info(p).map_or_else(
                |e| {
                    log::warn!("{}", e);
                    None
                },
                Some,
            )
        })
        .or_else(|| {
            utils::read_meta_info(song_list[0].song_path.as_str()).map_or_else(
                |e| {
                    log::warn!("{}", e);
                    None
                },
                Some,
            )
        })
        .or_else(|| {
            song_list.iter().find_map(|s| {
                utils::read_meta_info(&s.song_path).map_or_else(
                    |e| {
                        log::warn!("{}", e);
                        None
                    },
                    Some,
                )
            })
        });

    let mut cur_song_info = match cur_song_info {
        Some(info) => info,
        None => {
            log::error!("all songs failed to load, clearing song state");
            clear_song_state(ui);
            return None;
        }
    };
    cur_song_info.id = song_list
        .iter()
        .find(|x| x.song_path == cur_song_info.song_path)
        .map(|x| x.id)
        .unwrap_or(0);
    let dura = cur_song_info
        .clone()
        .duration
        .split(':')
        .map(|x| x.parse::<f32>().unwrap_or(0.))
        .rev()
        .reduce(|acc, x| acc + x * 60.)
        .unwrap_or(0.);
    playback.set_duration(dura);
    display.set_current_song(cur_song_info.clone());
    {
        let wf_path = cur_song_info.song_path.clone();
        let ui_weak_wf = ui.as_weak();
        std::thread::spawn(move || {
            let wf = utils::read_waveform(std::path::Path::new(wf_path.as_str()), 200);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak_wf.upgrade() {
                    ui.global::<PlaybackGlobal>().set_waveform(wf.as_slice().into());
                }
            });
        });
    }
    let cover = utils::read_album_cover(&cur_song_info.song_path);
    let cover = match cover {
        Some((buffer, width, height)) => {
            let mut pixel_buffer = slint::SharedPixelBuffer::new(width, height);
            let pixel_buffer_data = pixel_buffer.make_mut_bytes();
            pixel_buffer_data.copy_from_slice(&buffer);
            slint::Image::from_rgba8(pixel_buffer)
        }
        None => utils::get_default_album_cover(),
    };
    display.set_album_image(cover);
    display.set_lyrics(utils::read_lyrics(&cur_song_info.song_path).as_slice().into());
    playback.set_spectrum(default_spectrum().as_slice().into());
    let mut history = display.get_play_history().iter().collect::<Vec<_>>();
    history.push(cur_song_info.clone());
    display.set_play_history(history.as_slice().into());
    display.set_history_index(0);
    Some((cur_song_info, cfg.volume, cfg.progress, cfg.show_spectrum))
}

fn set_start_ui_state_from_file(
    ui: &MainWindow,
    cfg: &Config,
    file: &std::path::Path,
) -> Option<(SongInfo, f32, bool)> {
    log::info!("set_start_ui_state_from_file: file={:?}", file);

    let display = ui.global::<DisplayGlobal>();
    let app_font = utils::get_default_font_family();
    display.set_app_font_family(app_font.into());

    let song_dir = file.parent()?;
    let song_list = utils::read_song_list(song_dir, SortKey::BySongName, true);
    log::info!("song_list len: {}", song_list.len());
    if song_list.is_empty() {
        log::warn!("song list is empty in directory: {:?}", song_dir);
        return None;
    }

    apply_config_to_ui(ui, cfg);
    display.set_song_list(song_list.as_slice().into());

    let mut cur_song_info = utils::read_meta_info(file).ok()?;
    log::info!("cur_song_info: {:?}", cur_song_info.song_path);
    log::info!(
        "song_list paths: {:?}",
        song_list.iter().map(|s| s.song_path.clone()).collect::<Vec<_>>()
    );
    cur_song_info.id = song_list
        .iter()
        .find(|x| x.song_path == cur_song_info.song_path)
        .map(|x| x.id)
        .unwrap_or(0);

    let dura = cur_song_info
        .duration
        .split(':')
        .map(|x| x.parse::<f32>().unwrap_or(0.))
        .rev()
        .reduce(|acc, x| acc + x * 60.)
        .unwrap_or(0.);

    let playback = ui.global::<PlaybackGlobal>();
    playback.set_duration(dura);
    playback.set_progress(0.0);
    playback.set_paused(false);
    playback.set_user_listening(true);

    display.set_current_song(cur_song_info.clone());
    {
        let wf_path = cur_song_info.song_path.clone();
        let ui_weak_wf = ui.as_weak();
        std::thread::spawn(move || {
            let wf = utils::read_waveform(std::path::Path::new(wf_path.as_str()), 200);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak_wf.upgrade() {
                    ui.global::<PlaybackGlobal>().set_waveform(wf.as_slice().into());
                }
            });
        });
    }
    let cover = utils::read_album_cover(&cur_song_info.song_path);
    let cover = match cover {
        Some((buffer, width, height)) => {
            let mut pixel_buffer = slint::SharedPixelBuffer::new(width, height);
            pixel_buffer.make_mut_bytes().copy_from_slice(&buffer);
            slint::Image::from_rgba8(pixel_buffer)
        }
        None => utils::get_default_album_cover(),
    };
    display.set_album_image(cover);
    display.set_lyrics(utils::read_lyrics(&cur_song_info.song_path).as_slice().into());
    playback.set_spectrum(default_spectrum().as_slice().into());

    Some((cur_song_info, cfg.volume, cfg.show_spectrum))
}

fn set_start_player_state(
    player: &rodio::Player,
    cur_song_info: &SongInfo,
    volume: f32,
    spectrum_enabled: Arc<AtomicBool>,
    fft_tx: &mpsc::SyncSender<SpectrumChunk>,
) {
    let file = std::fs::File::open(&cur_song_info.song_path)
        .unwrap_or_else(|_| panic!("failed to open audio file: {}", cur_song_info.song_path));
    let source = Decoder::try_from(file).expect("failed to decode audio file");
    let tap = TapSource::new(source, fft_tx.clone(), spectrum_enabled.clone());
    player.append(tap);
    player.play();
    player.set_volume(volume);
}

fn start_player_backend_thread(
    rx: mpsc::Receiver<PlayerCommand>,
    ui_weak: slint::Weak<MainWindow>,
    player_clone: Arc<Mutex<rodio::Player>>,
    fft_tx: mpsc::SyncSender<SpectrumChunk>,
    spectrum_enabled: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        log::info!("player thread running...");
        while let Ok(cmd) = rx.recv() {
            match cmd {
                PlayerCommand::Play(song_info, trigger) => {
                    let file = std::fs::File::open(&song_info.song_path)
                        .expect("failed to open audio file");
                    let source = Decoder::try_from(file).expect("failed to decode audio file");
                    let dura = source.total_duration().map(|d| d.as_secs_f32()).unwrap_or(0.0);
                    let lyrics = utils::read_lyrics(&song_info.song_path);
                    let player_guard = player_clone.lock().unwrap();
                    player_guard.clear();
                    let tap = TapSource::new(source, fft_tx.clone(), spectrum_enabled.clone());
                    player_guard.append(tap);
                    player_guard.play();
                    log::info!("start playing: <{}>", song_info.song_name);
                    let cover = utils::read_album_cover(&song_info.song_path);
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let display = ui.global::<DisplayGlobal>();
                            match trigger {
                                TriggerSource::ClickItem => {
                                    let mut history =
                                        display.get_play_history().iter().collect::<Vec<_>>();
                                    history.push(song_info.clone());
                                    display.set_play_history(history.as_slice().into());
                                    display.set_history_index(0);
                                }
                                TriggerSource::Prev => {
                                    let history =
                                        display.get_play_history().iter().collect::<Vec<_>>();
                                    let new_index = display.get_history_index() + 1;
                                    display
                                        .set_history_index(new_index.min(history.len() as i32 - 1));
                                }
                                TriggerSource::Next => {
                                    if display.get_history_index() > 0 {
                                        display.set_history_index(display.get_history_index() - 1);
                                    } else {
                                        if ui.global::<PlaybackGlobal>().get_play_mode()
                                            != PlayMode::Recursive
                                        {
                                            let mut history = display
                                                .get_play_history()
                                                .iter()
                                                .collect::<Vec<_>>();
                                            history.push(song_info.clone());
                                            display.set_play_history(history.as_slice().into());
                                        }
                                        display.set_history_index(0);
                                    }
                                }
                            }

                            display.set_current_song(song_info.clone());
                            let wf_path = song_info.song_path.clone();
                            let ui_weak_wf = ui_weak.clone();
                            std::thread::spawn(move || {
                                let wf = utils::read_waveform(std::path::Path::new(wf_path.as_str()), 200);
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = ui_weak_wf.upgrade() {
                                        ui.global::<PlaybackGlobal>().set_waveform(wf.as_slice().into());
                                    }
                                });
                            });
                            display.set_lyrics(lyrics.as_slice().into());
                            display.set_lyric_viewport_y(0.);

                            let playback = ui.global::<PlaybackGlobal>();
                            playback.set_paused(false);
                            playback.set_progress(0.0);
                            playback.set_duration(dura);
                            playback.set_user_listening(true);

                            let cover = match cover {
                                Some((buffer, width, height)) => {
                                    let mut pixel_buffer =
                                        slint::SharedPixelBuffer::new(width, height);
                                    let pixel_buffer_data = pixel_buffer.make_mut_bytes();
                                    pixel_buffer_data.copy_from_slice(&buffer);
                                    slint::Image::from_rgba8(pixel_buffer)
                                }
                                None => utils::get_default_album_cover(),
                            };
                            display.set_album_image(cover);
                        }
                    })
                    .unwrap();
                }
                PlayerCommand::Pause => {
                    let player_guard = player_clone.lock().unwrap();
                    let ui_weak = ui_weak.clone();
                    if player_guard.empty() {
                        slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                let display = ui.global::<DisplayGlobal>();
                                if let Some(song) = display.get_song_list().iter().next() {
                                    ui.invoke_play(song.clone(), TriggerSource::ClickItem);
                                    ui.global::<PlaybackGlobal>().set_paused(false);
                                }
                            }
                        })
                        .unwrap();
                    } else {
                        let paused = player_guard.is_paused();
                        if paused {
                            player_guard.play();
                        } else {
                            player_guard.pause();
                        }
                        slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                let playback = ui.global::<PlaybackGlobal>();
                                playback.set_paused(!paused);
                                playback.set_user_listening(true);
                            }
                        })
                        .unwrap();
                    }
                }
                PlayerCommand::ChangeProgress(new_progress) => {
                    let player_guard = player_clone.lock().unwrap();
                    match player_guard.try_seek(Duration::from_secs_f32(new_progress)) {
                        Ok(_) => {
                            let ui_weak = ui_weak.clone();
                            slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.global::<PlaybackGlobal>().set_progress(new_progress);
                                }
                            })
                            .unwrap();
                        }
                        Err(e) => {
                            log::error!("Failed to seek: <{}>", e);
                        }
                    }
                }
                PlayerCommand::PlayNext => {
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let display = ui.global::<DisplayGlobal>();
                            let song_list: Vec<_> = display.get_song_list().iter().collect();
                            if song_list.is_empty() {
                                return;
                            }
                            let id = display.get_current_song().id as usize;
                            if id + 1 >= song_list.len() {
                                log::info!("reached end of list, not playing next");
                                return;
                            }
                            if let Some(song) = song_list.get(id + 1) {
                                ui.invoke_play(song.clone(), TriggerSource::Next);
                            }
                        }
                    })
                    .unwrap();
                }
                PlayerCommand::PlayPrev => {
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let display = ui.global::<DisplayGlobal>();
                            let song_list: Vec<_> = display.get_song_list().iter().collect();
                            if song_list.is_empty() {
                                return;
                            }
                            let id = display.get_current_song().id as usize;
                            if id == 0 {
                                log::info!("already at start of list, not playing prev");
                                return;
                            }
                            if let Some(song) = song_list.get(id - 1) {
                                ui.invoke_play(song.clone(), TriggerSource::Prev);
                            }
                        }
                    })
                    .unwrap();
                }
                PlayerCommand::SwitchMode(m) => {
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.global::<PlaybackGlobal>().set_play_mode(m);
                        }
                    })
                    .unwrap();
                }
                PlayerCommand::RefreshSongList(path) => {
                    let new_list = utils::read_song_list(&path, SortKey::BySongName, true);
                    let ui_weak = ui_weak.clone();
                    let player_clone = player_clone.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let display = ui.global::<DisplayGlobal>();
                            display.set_song_list(new_list.as_slice().into());
                            display.set_sort_key(SortKey::BySongName);
                            display.set_sort_ascending(true);
                            if let Some(first_song) = new_list.first() {
                                ui.invoke_play(first_song.clone(), TriggerSource::ClickItem);
                            } else {
                                let player_guard = player_clone.lock().unwrap();
                                player_guard.clear();
                                clear_song_state(&ui);
                            }
                        }
                    })
                    .unwrap();
                }
                PlayerCommand::LoadSongEditMetadata(song) => {
                    let result = utils::read_song_edit_metadata(&song.song_path);
                    let ui_weak = ui_weak.clone();
                    match result {
                        Ok(metadata) => {
                            slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    let has_cover = metadata.cover.is_some();
                                    let cover = metadata.cover.map_or_else(
                                        utils::get_default_album_cover,
                                        |cover| {
                                            rgba_to_slint_image(
                                                cover.rgba,
                                                cover.width,
                                                cover.height,
                                            )
                                        },
                                    );
                                    ui.set_editing_song(song);
                                    ui.set_edit_album(metadata.album.into());
                                    ui.set_edit_cover_preview(cover);
                                    ui.set_edit_has_cover(has_cover);
                                    ui.set_edit_cover_path("".into());
                                    ui.set_edit_cover_name("".into());
                                    ui.set_edit_lyrics_preview(metadata.lyrics.as_str().into());
                                    ui.set_edit_has_lyrics(!metadata.lyrics.trim().is_empty());
                                    ui.set_edit_lyrics_path("".into());
                                    ui.set_edit_lyrics_name("".into());
                                    ui.set_edit_popup_saving(false);
                                    ui.set_edit_popup_error("".into());
                                    ui.set_edit_popup_invalid_input(false);
                                    ui.set_edit_popup_song_missing(false);
                                    ui.invoke_show_song_edit_popup();
                                }
                            })
                            .unwrap();
                        }
                        Err(error) => {
                            let message = error.to_string();
                            slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_operation_error_message(message.into());
                                    ui.invoke_show_operation_error();
                                }
                            })
                            .unwrap();
                        }
                    }
                }
                PlayerCommand::UpdateSongMetadata(path, title, artist, album, cover, lyrics) => {
                    let result = utils::write_song_metadata(
                        &path,
                        &title,
                        &artist,
                        &album,
                        cover.as_deref(),
                        lyrics.as_deref(),
                    )
                    .and_then(|()| {
                        let song = utils::read_meta_info(&path)?;
                        let metadata = utils::read_song_edit_metadata(&path)?;
                        Ok((song, metadata))
                    });
                    let ui_weak = ui_weak.clone();
                    match result {
                        Ok((song, metadata)) => {
                            slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    let display = ui.global::<DisplayGlobal>();
                                    let path = song.song_path.clone();
                                    let mut songs: Vec<_> =
                                        display.get_song_list().iter().collect();
                                    let Some(existing) =
                                        songs.iter_mut().find(|item| item.song_path == path)
                                    else {
                                        ui.set_edit_popup_saving(false);
                                        ui.set_edit_popup_song_missing(true);
                                        return;
                                    };
                                    let mut updated_song = song;
                                    updated_song.id = existing.id;
                                    *existing = updated_song.clone();
                                    utils::sort_song_infos(
                                        &mut songs,
                                        display.get_sort_key(),
                                        display.get_sort_ascending(),
                                    );
                                    let current_path = display.get_current_song().song_path;
                                    if path == current_path.as_str()
                                        && let Some(current) =
                                            songs.iter().find(|item| item.song_path == current_path)
                                    {
                                        display.set_current_song(current.clone());
                                        display.set_lyrics(
                                            utils::parse_lyrics(&metadata.lyrics).as_slice().into(),
                                        );
                                        display.set_album_image(metadata.cover.map_or_else(
                                            utils::get_default_album_cover,
                                            |cover| {
                                                rgba_to_slint_image(
                                                    cover.rgba,
                                                    cover.width,
                                                    cover.height,
                                                )
                                            },
                                        ));
                                    }
                                    display.set_song_list(songs.as_slice().into());
                                    let results = utils::search_songs(
                                        display.get_search_query().as_str(),
                                        &songs,
                                    );
                                    display.set_search_results(results.as_slice().into());
                                    ui.invoke_metadata_saved();
                                }
                            })
                            .unwrap();
                        }
                        Err(error) => {
                            let message = error.to_string();
                            slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_edit_popup_saving(false);
                                    ui.set_edit_popup_error(message.into());
                                }
                            })
                            .unwrap();
                        }
                    }
                }
                PlayerCommand::DeleteSong(path) => match std::fs::remove_file(&path) {
                    Ok(()) => {
                        let path_string = path.display().to_string();
                        let ui_weak = ui_weak.clone();
                        let player_clone = player_clone.clone();
                        slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                let display = ui.global::<DisplayGlobal>();
                                let current_song = display.get_current_song();
                                let deleting_current = current_song.song_path == path_string;
                                let mut songs: Vec<_> = display.get_song_list().iter().collect();
                                let Some(removed_index) =
                                    songs.iter().position(|song| song.song_path == path_string)
                                else {
                                    return;
                                };
                                songs.remove(removed_index);
                                utils::sort_song_infos(
                                    &mut songs,
                                    display.get_sort_key(),
                                    display.get_sort_ascending(),
                                );
                                display.set_song_list(songs.as_slice().into());
                                let results = utils::search_songs(
                                    display.get_search_query().as_str(),
                                    &songs,
                                );
                                display.set_search_results(results.as_slice().into());

                                let mut history: Vec<_> =
                                    display.get_play_history().iter().collect();
                                history.retain(|song| song.song_path != path_string);
                                display.set_play_history(history.as_slice().into());
                                let max_history_index = history.len().saturating_sub(1) as i32;
                                display.set_history_index(
                                    display.get_history_index().clamp(0, max_history_index),
                                );

                                if deleting_current {
                                    player_clone.lock().unwrap().clear();
                                    if let Some(next_song) =
                                        songs.get(removed_index.min(songs.len().saturating_sub(1)))
                                    {
                                        ui.invoke_play(next_song.clone(), TriggerSource::ClickItem);
                                    } else {
                                        clear_song_state(&ui);
                                    }
                                } else if let Some(current) = songs
                                    .iter()
                                    .find(|song| song.song_path == current_song.song_path)
                                {
                                    display.set_current_song(current.clone());
                                }
                            }
                        })
                        .unwrap();
                    }
                    Err(error) => {
                        let message = error.to_string();
                        let ui_weak = ui_weak.clone();
                        slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_operation_error_message(message.into());
                                ui.invoke_show_operation_error();
                            }
                        })
                        .unwrap();
                    }
                },
                PlayerCommand::SortSongList(key, ascending) => {
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let display = ui.global::<DisplayGlobal>();
                            let mut song_list: Vec<_> = display.get_song_list().iter().collect();
                            if song_list.is_empty() {
                                return;
                            }
                            utils::sort_song_infos(&mut song_list, key, ascending);
                            let new_cur_song = song_list
                                .iter()
                                .find(|x| x.song_path == display.get_current_song().song_path)
                                .unwrap();
                            display.set_current_song(new_cur_song.clone());
                            display.set_sort_key(key);
                            display.set_sort_ascending(ascending);
                            display.set_last_sort_key(key);
                            display.set_song_list(song_list.as_slice().into());
                        }
                    })
                    .unwrap();
                }
                PlayerCommand::SetLang(lang) => {
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            slint::select_bundled_translation(&lang)
                                .expect("failed to set language");
                            ui.global::<DisplayGlobal>().set_lang(lang.into());
                        }
                    })
                    .unwrap()
                }
                PlayerCommand::ChangeVolume(v) => {
                    let player_guard = player_clone.lock().unwrap();
                    player_guard.set_volume(v);
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.global::<PlaybackGlobal>().set_volume(v);
                        }
                    })
                    .unwrap()
                }
                PlayerCommand::SetShowSpectrum(show) => {
                    spectrum_enabled.store(show, Ordering::Relaxed);
                    let ui_weak = ui_weak.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let playback = ui.global::<PlaybackGlobal>();
                            playback.set_show_spectrum(show);
                            if !show {
                                playback.set_spectrum(default_spectrum().as_slice().into());
                            }
                        }
                    })
                    .unwrap();
                }
            }
        }
    });
}

fn register_ui_callbacks(ui: &MainWindow, tx: mpsc::Sender<PlayerCommand>, tray_available: bool) {
    {
        let tx = tx.clone();
        ui.on_play(move |song_info: SongInfo, trigger: TriggerSource| {
            log::info!("request to play: <{}> from source <{:?}>", song_info.song_name, trigger);
            tx.send(PlayerCommand::Play(song_info, trigger)).expect("failed to send play command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_toggle_play(move || {
            tx.send(PlayerCommand::Pause).expect("failed to send pause command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_change_progress(move |new_progress: f32| {
            tx.send(PlayerCommand::ChangeProgress(new_progress))
                .expect("failed to send change progress command");
        });
    }
    {
        ui.on_prev_lyric_time(|progress: f32, lyrics: slint::ModelRc<LyricItem>| -> f32 {
            let mut best = 0.0f32;
            for i in 0..lyrics.row_count() {
                if let Some(item) = lyrics.row_data(i)
                    && item.time < progress - 0.5
                    && item.time > best
                {
                    best = item.time;
                }
            }
            best
        });
    }
    {
        ui.on_next_lyric_time(|progress: f32, lyrics: slint::ModelRc<LyricItem>| -> f32 {
            let mut best = 1_000_000_000.0f32;
            for i in 0..lyrics.row_count() {
                if let Some(item) = lyrics.row_data(i)
                    && item.time > progress + 0.5
                    && item.time < best
                {
                    best = item.time;
                }
            }
            if best == 1_000_000_000.0f32 {
                progress
            } else {
                best
            }
        });
    }
    {
        let tx = tx.clone();
        ui.on_play_next(move || {
            tx.send(PlayerCommand::PlayNext).expect("failed to send play next command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_play_prev(move || {
            tx.send(PlayerCommand::PlayPrev).expect("failed to send play prev command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_switch_mode(move |play_mode| {
            tx.send(PlayerCommand::SwitchMode(play_mode))
                .expect("failed to send switch mode command");
        });
    }

    {
        let tx = tx.clone();
        ui.on_sort_song_list(move |key, ascending| {
            tx.send(PlayerCommand::SortSongList(key, ascending))
                .expect("failed to send sort song list command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_set_lang(move |lang| {
            tx.send(PlayerCommand::SetLang(lang.as_str().into()))
                .expect("failed to send set language command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_change_volume(move |v| {
            tx.send(PlayerCommand::ChangeVolume(v)).expect("failed to send change volume command");
        });
    }
    {
        let tx = tx.clone();
        ui.on_set_show_spectrum(move |show| {
            tx.send(PlayerCommand::SetShowSpectrum(show))
                .expect("failed to send set show_spectrum command");
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_search_songs(move |query| {
            if let Some(ui) = ui_weak.upgrade() {
                let display = ui.global::<DisplayGlobal>();
                let all_songs: Vec<SongInfo> = display.get_song_list().iter().collect();
                let results = utils::search_songs(query.as_str(), &all_songs);
                display.set_search_results(results.as_slice().into());
            }
        });
    }
    {
        let tx = tx.clone();
        ui.on_load_song_edit_metadata(move |song| {
            tx.send(PlayerCommand::LoadSongEditMetadata(song))
                .expect("failed to send song metadata load command");
        });
    }
    {
        let tx = tx.clone();
        let ui_weak = ui.as_weak();
        ui.on_save_song_metadata(move |song, title, artist, album, cover_path, lyrics_path| {
            if title.trim().is_empty() || artist.trim().is_empty() {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_edit_popup_saving(false);
                    ui.set_edit_popup_invalid_input(true);
                }
                return;
            }
            tx.send(PlayerCommand::UpdateSongMetadata(
                PathBuf::from(song.song_path.as_str()),
                title.to_string(),
                artist.to_string(),
                album.to_string(),
                (!cover_path.is_empty()).then(|| PathBuf::from(cover_path.as_str())),
                (!lyrics_path.is_empty()).then(|| PathBuf::from(lyrics_path.as_str())),
            ))
            .expect("failed to send metadata update command");
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_select_song_cover(move || {
            let Some(path) = rfd::FileDialog::new()
                .add_filter("Cover images", &["png", "jpg", "jpeg"])
                .pick_file()
            else {
                return;
            };
            match utils::load_uploaded_cover(&path) {
                Ok(cover) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        let preview = cover.preview;
                        ui.set_edit_cover_preview(rgba_to_slint_image(
                            preview.rgba,
                            preview.width,
                            preview.height,
                        ));
                        ui.set_edit_has_cover(true);
                        ui.set_edit_cover_path(path.display().to_string().into());
                        ui.set_edit_cover_name(
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or_default()
                                .into(),
                        );
                        ui.set_edit_popup_error("".into());
                    }
                }
                Err(error) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_edit_popup_error(error.to_string().into());
                    }
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_select_song_lyrics(move || {
            let Some(path) = rfd::FileDialog::new().add_filter("LRC", &["lrc"]).pick_file() else {
                return;
            };
            match utils::read_uploaded_lyrics(&path) {
                Ok(lyrics) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_edit_lyrics_preview(lyrics.into());
                        ui.set_edit_has_lyrics(true);
                        ui.set_edit_lyrics_path(path.display().to_string().into());
                        ui.set_edit_lyrics_name(
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or_default()
                                .into(),
                        );
                        ui.set_edit_popup_error("".into());
                    }
                }
                Err(error) => {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_edit_popup_error(error.to_string().into());
                    }
                }
            }
        });
    }
    {
        let tx = tx.clone();
        ui.on_delete_song(move |song| {
            tx.send(PlayerCommand::DeleteSong(PathBuf::from(song.song_path.as_str())))
                .expect("failed to send delete song command");
        });
    }

    tx.send(PlayerCommand::SetShowSpectrum(ui.global::<PlaybackGlobal>().get_show_spectrum()))
        .expect("failed to send initial show_spectrum command");



    {
        let ui_weak = ui.as_weak();
        ui.on_set_follow_system_theme(move |follow| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<DisplayGlobal>().set_follow_system_theme(follow);
                if follow {
                    let is_light = is_system_light();
                    ui.invoke_set_light_theme(is_light);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_set_close_to_tray(move |close_to_tray| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.global::<DisplayGlobal>().set_close_to_tray(close_to_tray);
            }
        });
    }

    let ui_weak = ui.as_weak();
    ui.on_window_minimize(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.window().set_minimized(true);
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_window_maximize(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let window = ui.window();
            window.set_maximized(!window.is_maximized());
        }
    });
    let ui_weak = ui.as_weak();
    ui.on_window_close(move || {
        if let Some(ui) = ui_weak.upgrade() {
            save_ui_state(&ui);
            if tray_available && ui.global::<DisplayGlobal>().get_close_to_tray() {
                let _ = ui.window().hide();
            } else {
                slint::quit_event_loop().ok();
            }
        }
    });

    ui.on_format_duration(|dura| {
        format!("{:02}:{:02}", (dura as u32) / 60, (dura as u32) % 60).to_shared_string()
    });

    ui.on_open_url_in_browser(|url| match open::that(&url) {
        Ok(()) => log::info!("Opened '{}' successfully.", url),
        Err(err) => log::warn!("An error occurred when opening '{}': {}", url, err),
    });
}

fn build_progress_timer(
    ui_weak: slint::Weak<MainWindow>,
    player_clone: Arc<Mutex<rodio::Player>>,
) -> slint::Timer {
    let timer = slint::Timer::default();
    let mut last_viewport_y = 0f32;
    let mut scroll_cooldown = 0i32;
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
        if let Some(ui) = ui_weak.upgrade() {
            let playback = ui.global::<PlaybackGlobal>();
            let display = ui.global::<DisplayGlobal>();
            if playback.get_paused() {
                return;
            }
            let player_guard = player_clone.lock().unwrap();
            if !playback.get_dragging() {
                playback.set_progress(player_guard.get_pos().as_secs_f32());
            }

            let current_y = display.get_lyric_viewport_y();
            if current_y != last_viewport_y && scroll_cooldown == 0 {
                scroll_cooldown = 25;
            }
            if scroll_cooldown > 0 {
                scroll_cooldown -= 1;
                last_viewport_y = current_y;
            } else {
                for (idx, item) in display.get_lyrics().iter().enumerate() {
                    let delta = item.time - playback.get_progress();
                    if delta < 0. && delta > -0.20 {
                        let new_y = if idx <= 5 {
                            0.
                        } else {
                            (5_f32 - idx as f32) * display.get_lyric_line_height()
                        };
                        display.set_lyric_viewport_y(new_y);
                        last_viewport_y = new_y;
                        break;
                    }
                }
            }
            if player_guard.empty() && playback.get_user_listening() {
    log::info!("song ended, stopping playback (no auto-next)");
    playback.set_paused(true);
    playback.set_user_listening(false);
}
        }
    });
    timer
}

fn build_spectrum_timer(
    ui_weak: slint::Weak<MainWindow>,
    spectrum_data: Arc<Mutex<Vec<f32>>>,
) -> slint::Timer {
    let spectrum_timer = slint::Timer::default();
    spectrum_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(SPECTRUM_UPDATE_MS),
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                let playback = ui.global::<PlaybackGlobal>();
                if playback.get_paused() || !playback.get_show_spectrum() {
                    return;
                }
                if let Ok(guard) = spectrum_data.lock() {
                    playback.set_spectrum(guard.as_slice().into());
                }
            }
        },
    );
    spectrum_timer
}

fn save_ui_state(ui: &MainWindow) {
    let display = ui.global::<DisplayGlobal>();
    let playback = ui.global::<PlaybackGlobal>();
    Config::save(Config {
        current_song_path: Some(display.get_current_song().song_path.as_str().into()),
        progress: playback.get_progress(),
        play_mode: playback.get_play_mode(),
        sort_key: display.get_sort_key(),
        sort_ascending: display.get_sort_ascending(),
        lang: display.get_lang().into(),
        light_ui: display.get_light_ui(),
        follow_system_theme: display.get_follow_system_theme(),
        volume: playback.get_volume(),
        show_spectrum: playback.get_show_spectrum(),
        close_to_tray: display.get_close_to_tray(),
        current_page: ui.get_current_page(),
        sidebar_expanded: ui.get_sidebar_expanded(),
        gallery_viewport_y: display.get_gallery_viewport_y(),
    });
}

fn register_tray_callbacks(ui: &MainWindow, tray: &AppTray, tx: mpsc::Sender<PlayerCommand>) {
    let ui_weak = ui.as_weak();
    tray.on_show_window(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.window().set_minimized(false);
            if let Err(error) = ui.window().show() {
                log::warn!("failed to show window from tray menu: {error}");
            }
        }
    });


    tray.on_exit_app(|| {
        slint::quit_event_loop().ok();
    });
}

fn build_theme_timer(ui_weak: slint::Weak<MainWindow>) -> slint::Timer {
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
        if let Some(ui) = ui_weak.upgrade() {
            let display = ui.global::<DisplayGlobal>();
            if display.get_follow_system_theme() {
                let is_light = is_system_light();
                let current = display.get_light_ui();
                if current != is_light {
                    ui.invoke_set_light_theme(is_light);
                }
            }
        }
    });
    timer
}

fn center_window(ui: &MainWindow) -> bool {
    let result = ui.window().with_winit_window(|w| {
        let window_size = w.inner_size();
        if window_size.width == 0 || window_size.height == 0 {
            return None;
        }
        let monitor = match w.current_monitor() {
            Some(m) => m,
            None => return None,
        };
        let monitor_size = monitor.size();
        let monitor_pos = monitor.position();
        let x = monitor_pos.x + (monitor_size.width as i32 - window_size.width as i32) / 2;
        let y = monitor_pos.y + (monitor_size.height as i32 - window_size.height as i32) / 2;
        Some((x, y))
    });

    if let Some(Some((x, y))) = result {
        ui.window().set_position(slint::PhysicalPosition::new(x, y));
        true
    } else {
        false
    }
}

fn is_runtime_check_argument(mut args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    args.next();
    args.next().is_some_and(|arg| arg == "--check-runtime")
}

fn initial_file_argument(mut args: impl Iterator<Item = std::ffi::OsString>) -> Option<PathBuf> {
    args.next();
    let arg = args.next()?;
    if arg == "--check-runtime" {
        return None;
    }
    let path = PathBuf::from(arg);
    path.is_file().then_some(path)
}

#[cfg(target_os = "windows")]
fn ensure_file_associations() {
    use winreg::RegKey;
    use winreg::enums::*;

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => { log::warn!("ensure_file_associations: cannot get exe: {e}"); return; }
    };
    let exe_str = exe.to_string_lossy().to_string();
    let expected = format!("\"{}\" \"%1\"", exe_str);

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let classes = match hkcu.open_subkey_with_flags("Software\\Classes", KEY_READ | KEY_WRITE) {
        Ok(k) => k,
        Err(e) => { log::warn!("ensure_file_associations: cannot open Classes: {e}"); return; }
    };

    let cmd_path = "Zeedle.mp3\\shell\\open\\command";
    let current = classes
        .open_subkey_with_flags(cmd_path, KEY_READ)
        .ok()
        .and_then(|k| k.get_value::<String, _>("").ok());
    if current.as_deref() == Some(expected.as_str()) {
        return;
    }

    let exts = ["mp3","flac","wav","ogg","aif","aiff","m4a"];
    for ext in exts {
        let prog_id = format!("Zeedle.{ext}");
        let base = format!("{prog_id}\\shell\\open\\command");
        if let Ok((cmd_key, _)) = classes.create_subkey(&base) {
            let _ = cmd_key.set_value("", &format!("\"{}\" \"%1\"", exe_str));
        }
        if let Ok((prog_key, _)) = classes.create_subkey(&prog_id) {
            let _ = prog_key.set_value("", &format!("Zeedle Audio File (.{ext})"));
        }
        let owp = format!(".{ext}\\OpenWithProgids");
        if let Ok((owp_key, _)) = classes.create_subkey(&owp) {
            let _ = owp_key.set_value(&prog_id, &"");
        }
    }
    log::info!("ensure_file_associations: registered Zeedle ProgIDs");
}
fn main() {
    if is_runtime_check_argument(std::env::args_os()) {
        return;
    }

    let app_start = Instant::now();

    std::panic::set_hook(Box::new(|info| {
        log::error!("{}", info);
    }));

    logger::init_default_logger(None::<PathBuf>);
    #[cfg(target_os = "windows")]
    ensure_file_associations();

    let ins = single_instance::SingleInstance::new("Zeedle Music Player").unwrap();
    if !ins.is_single() {
        log::warn!("Vanilla player can only run one instance !");
        return;
    }

    let mut sink_handle =
        rodio::DeviceSinkBuilder::open_default_sink().expect("no output device available");
    sink_handle.log_on_drop(false);
    let _player = rodio::Player::connect_new(sink_handle.mixer());
    let player = Arc::new(Mutex::new(_player));

    let (tx, rx) = mpsc::channel::<PlayerCommand>();

    let cfg = Config::load();
    let initial_file = initial_file_argument(std::env::args_os());
    log::info!("initial_file: {:?}", initial_file);
    let ui = MainWindow::new().expect("failed to create UI");
    let tray = match AppTray::new() {
        Ok(tray) => Some(tray),
        Err(error) => {
            log::warn!("system tray is unavailable: {error}");
            None
        }
    };
    let start_state = if let Some(ref file) = initial_file {
        set_start_ui_state_from_file(&ui, &cfg, file)
    } else {
        set_start_ui_state(&ui, &cfg).map(|(song, vol, _progress, show)| (song, vol, show))
    };
    log::info!(
        "start_state: {:?}",
        start_state.as_ref().map(|(s, _, _)| s.song_path.clone())
    );

    let spectrum_data = Arc::new(Mutex::new(default_spectrum()));
    let spectrum_enabled: Arc<AtomicBool>;
    let (fft_tx, fft_rx) = mpsc::sync_channel::<SpectrumChunk>(4);
    if let Some((cur_song_info, volume, show_spectrum)) = start_state {
        log::info!("starting player with: {}", cur_song_info.song_path);
        spectrum_enabled = Arc::new(AtomicBool::new(show_spectrum));
        set_start_player_state(
            &player.lock().unwrap(),
            &cur_song_info,
            volume,
            spectrum_enabled.clone(),
            &fft_tx,
        );
    } else {
        spectrum_enabled = Arc::new(AtomicBool::new(true));
    }

    try_start_spectrum_worker(fft_rx, spectrum_data.clone(), spectrum_enabled.clone());

    start_player_backend_thread(
        rx,
        ui.as_weak(),
        player.clone(),
        fft_tx.clone(),
        spectrum_enabled.clone(),
    );

    register_ui_callbacks(&ui, tx.clone(), tray.is_some());
    if let Some(tray) = tray.as_ref() {
        register_tray_callbacks(&ui, tray, tx.clone());
    }

    let _progress_timer = build_progress_timer(ui.as_weak(), player.clone());
    let _spectrum_timer = build_spectrum_timer(ui.as_weak(), spectrum_data.clone());
    let _theme_timer = build_theme_timer(ui.as_weak());

    let centered = Rc::new(Cell::new(false));
    let _center_timer = {
        let ui_weak = ui.as_weak();
        let centered_clone = centered.clone();
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
            if centered_clone.get() {
                return;
            }
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            if center_window(&ui) {
                centered_clone.set(true);
            }
        });
        timer
    };

    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id("Zeedle").expect("failed to set xdg app id");

    log::info!("ui state initialized, take: {:?}", app_start.elapsed());
    ui.run().expect("failed to run UI");

    log::info!("saving config...");
    save_ui_state(&ui);
    log::info!("app exited");
}

#[cfg(test)]
mod runtime_check_argument_tests {
    use std::ffi::OsString;

    #[test]
    fn recognizes_the_runtime_check_argument() {
        let args = ["zeedle", "--check-runtime"].into_iter().map(OsString::from);
        assert!(super::is_runtime_check_argument(args));
    }

    #[test]
    fn ignores_other_arguments() {
        let args = ["zeedle", "--help"].into_iter().map(OsString::from);
        assert!(!super::is_runtime_check_argument(args));
    }
}

