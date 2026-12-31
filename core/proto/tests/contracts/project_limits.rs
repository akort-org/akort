// SPDX-License-Identifier: AGPL-3.0-only

use akort_proto::{
    ConversionError, MAX_FAVICON_BYTES, MAX_FAVICON_PATH_BYTES, MAX_ICON_EMOJI_BYTES,
    MAX_ICON_MONOGRAM_CHARS, MAX_ICON_NAME_BYTES, MAX_MISSION_TARGET_FOLDERS,
    MAX_TRACKED_FOLDER_NAME_BYTES, MAX_TRACKED_FOLDER_PATH_BYTES, MAX_TRACKED_FOLDERS,
    MIN_MEMORY_LIMIT_MIB, PROJECT_COLORS, apply_memory_limit_update, is_absolute_folder_path,
    is_valid_secret_path, normalize_folder_path, normalize_tracked_folder_name,
    strip_windows_verbatim_drive, v1, validate_favicon_path, validate_memory_limits,
    validate_project_color, validate_project_icon, validate_project_settings,
    validate_target_folders, validate_tracked_folder, validate_tracked_folders,
};
use prost::Message;

fn lucide_icon(name: &str, color: &str) -> v1::ProjectIcon {
    v1::ProjectIcon {
        kind: Some(v1::project_icon::Kind::Lucide(v1::ProjectIconLucide {
            name: name.into(),
            color: color.into(),
        })),
    }
}

fn emoji_icon(emoji: &str, color: &str) -> v1::ProjectIcon {
    v1::ProjectIcon {
        kind: Some(v1::project_icon::Kind::Emoji(v1::ProjectIconEmoji {
            emoji: emoji.into(),
            color: color.into(),
        })),
    }
}

fn monogram_icon(text: &str, color: &str) -> v1::ProjectIcon {
    v1::ProjectIcon {
        kind: Some(v1::project_icon::Kind::Monogram(v1::ProjectIconMonogram {
            text: text.into(),
            color: color.into(),
        })),
    }
}

fn tracked_folder(path: &str, name: &str) -> v1::TrackedFolder {
    v1::TrackedFolder {
        path: path.into(),
        name: name.into(),
    }
}

#[test]
fn project_limit_constants_match_contract() {
    assert_eq!(PROJECT_COLORS.len(), 18);
    assert_eq!(MAX_TRACKED_FOLDERS, 128);
    assert_eq!(MAX_FAVICON_BYTES, 512 * 1024);
    assert_eq!(MAX_FAVICON_PATH_BYTES, 256);
    assert_eq!(MAX_ICON_NAME_BYTES, 64);
    assert_eq!(MAX_ICON_EMOJI_BYTES, 32);
    assert_eq!(MAX_ICON_MONOGRAM_CHARS, 3);
    assert_eq!(MAX_TRACKED_FOLDER_NAME_BYTES, 128);
    assert_eq!(MAX_TRACKED_FOLDER_PATH_BYTES, 1024);
    assert_eq!(MAX_MISSION_TARGET_FOLDERS, MAX_TRACKED_FOLDERS);
}

#[test]
fn project_colors_accept_exact_18_palette_and_reject_others() {
    let expected = [
        "gray", "red", "orange", "amber", "yellow", "lime", "green", "emerald", "teal", "cyan",
        "sky", "blue", "indigo", "violet", "purple", "fuchsia", "pink", "rose",
    ];
    assert_eq!(PROJECT_COLORS, expected);
    for color in expected {
        assert_eq!(validate_project_color(color), Ok(()), "color={color}");
    }

    assert_eq!(
        validate_project_color(""),
        Err(ConversionError::Missing { field: "color" })
    );
    for bad in [
        "Gray", "BLUE", " blue", "blue ", "black", "white", "slate", "neutral", "#ff0000",
    ] {
        assert!(
            matches!(
                validate_project_color(bad),
                Err(ConversionError::Invalid { field: "color", .. })
            ),
            "expected invalid color for {bad:?}"
        );
    }
}

#[test]
fn project_icon_validation_covers_all_variants_and_boundaries() {
    assert_eq!(
        validate_project_icon(&v1::ProjectIcon { kind: None }),
        Err(ConversionError::Missing { field: "icon.kind" })
    );

    let max_lucide = "a".repeat(MAX_ICON_NAME_BYTES);
    assert_eq!(
        validate_project_icon(&lucide_icon("folder", "blue")),
        Ok(())
    );
    assert_eq!(
        validate_project_icon(&lucide_icon("folder-git-2", "emerald")),
        Ok(())
    );
    assert_eq!(
        validate_project_icon(&lucide_icon(&max_lucide, "gray")),
        Ok(())
    );

    let over_lucide = "a".repeat(MAX_ICON_NAME_BYTES + 1);
    assert_eq!(
        validate_project_icon(&lucide_icon(&over_lucide, "gray")),
        Err(ConversionError::AboveMaximum {
            field: "icon.lucide.name",
            value: (MAX_ICON_NAME_BYTES + 1) as u64,
            max: MAX_ICON_NAME_BYTES as u64,
        })
    );
    assert_eq!(
        validate_project_icon(&lucide_icon("", "blue")),
        Err(ConversionError::Missing {
            field: "icon.lucide.name"
        })
    );
    for bad_name in [
        "-folder",
        "folder-",
        "folder--git",
        "-",
        "Folder",
        "folder_git",
        "folder git",
        "folder/git",
        "folder\0",
    ] {
        assert!(
            matches!(
                validate_project_icon(&lucide_icon(bad_name, "blue")),
                Err(ConversionError::Invalid {
                    field: "icon.lucide.name",
                    ..
                })
            ),
            "bad lucide name {bad_name:?}"
        );
    }
    assert!(validate_project_icon(&lucide_icon("folder", "invalid")).is_err());

    let max_emoji = "a".repeat(MAX_ICON_EMOJI_BYTES);
    assert_eq!(validate_project_icon(&emoji_icon("🚀", "orange")), Ok(()));
    assert_eq!(validate_project_icon(&emoji_icon("👨‍👩‍👧‍👦", "violet")), Ok(()));
    assert_eq!(validate_project_icon(&emoji_icon("❤️", "rose")), Ok(()));
    assert_eq!(
        validate_project_icon(&emoji_icon(&max_emoji, "amber")),
        Ok(())
    );
    assert_eq!(
        validate_project_icon(&emoji_icon("", "orange")),
        Err(ConversionError::Missing {
            field: "icon.emoji.emoji"
        })
    );
    for bad_emoji in ["   ", "\t", "🚀\n", "🚀\0", "\x7f🚀"] {
        assert!(
            matches!(
                validate_project_icon(&emoji_icon(bad_emoji, "orange")),
                Err(ConversionError::Invalid {
                    field: "icon.emoji.emoji",
                    ..
                })
            ),
            "bad emoji {bad_emoji:?}"
        );
    }
    let over_emoji = "🚀".repeat(9);
    assert!(over_emoji.len() > MAX_ICON_EMOJI_BYTES);
    assert_eq!(
        validate_project_icon(&emoji_icon(&over_emoji, "orange")),
        Err(ConversionError::AboveMaximum {
            field: "icon.emoji.emoji",
            value: over_emoji.len() as u64,
            max: MAX_ICON_EMOJI_BYTES as u64,
        })
    );
    assert!(validate_project_icon(&emoji_icon("🚀", "unknown")).is_err());

    assert_eq!(validate_project_icon(&monogram_icon("A", "sky")), Ok(()));
    assert_eq!(validate_project_icon(&monogram_icon("AK", "sky")), Ok(()));
    assert_eq!(validate_project_icon(&monogram_icon("AKR", "sky")), Ok(()));
    assert_eq!(validate_project_icon(&monogram_icon("αβγ", "teal")), Ok(()));
    assert_eq!(
        validate_project_icon(&monogram_icon(" AB ", "cyan")),
        Ok(())
    );
    assert_eq!(
        validate_project_icon(&monogram_icon("", "sky")),
        Err(ConversionError::Missing {
            field: "icon.monogram.text"
        })
    );
    for bad_mono in ["   ", "A\nB", "A\0", "\x1bA"] {
        assert!(
            matches!(
                validate_project_icon(&monogram_icon(bad_mono, "sky")),
                Err(ConversionError::Invalid {
                    field: "icon.monogram.text",
                    ..
                })
            ),
            "bad monogram {bad_mono:?}"
        );
    }
    assert_eq!(
        validate_project_icon(&monogram_icon("ABCD", "sky")),
        Err(ConversionError::AboveMaximum {
            field: "icon.monogram.text",
            value: 4,
            max: MAX_ICON_MONOGRAM_CHARS as u64,
        })
    );
    assert_eq!(
        validate_project_icon(&monogram_icon("αβγδ", "sky")),
        Err(ConversionError::AboveMaximum {
            field: "icon.monogram.text",
            value: 4,
            max: MAX_ICON_MONOGRAM_CHARS as u64,
        })
    );
    assert!(validate_project_icon(&monogram_icon("AK", "nope")).is_err());
}

#[test]
fn favicon_path_validation_enforces_relative_safe_extensions() {
    assert_eq!(validate_favicon_path(""), Ok(()));
    for valid in [
        "favicon.svg",
        "favicon.png",
        "favicon.ico",
        "favicon.webp",
        "favicon.jpg",
        "favicon.jpeg",
        "public/icons/app-logo.svg",
        "assets/Logo.PNG",
    ] {
        assert_eq!(validate_favicon_path(valid), Ok(()), "valid={valid}");
    }

    let exact_256 = format!("{}.png", "a".repeat(MAX_FAVICON_PATH_BYTES - 4));
    assert_eq!(exact_256.len(), MAX_FAVICON_PATH_BYTES);
    assert_eq!(validate_favicon_path(&exact_256), Ok(()));

    let over_256 = format!("{}.png", "a".repeat(MAX_FAVICON_PATH_BYTES - 3));
    assert_eq!(over_256.len(), MAX_FAVICON_PATH_BYTES + 1);
    assert_eq!(
        validate_favicon_path(&over_256),
        Err(ConversionError::AboveMaximum {
            field: "favicon_path",
            value: (MAX_FAVICON_PATH_BYTES + 1) as u64,
            max: MAX_FAVICON_PATH_BYTES as u64,
        })
    );

    for bad in [
        "/favicon.png",
        "/etc/passwd.png",
        "\\favicon.png",
        "assets\\favicon.png",
        "C:/favicon.png",
        "C:favicon.png",
        "../favicon.png",
        "assets/../favicon.png",
        "./favicon.png",
        "assets/./favicon.png",
        "assets//favicon.png",
        "assets/favicon.png/",
        "favicon\0.png",
        "favicon\n.png",
        "favicon.html",
        "favicon.js",
        "favicon.gif",
        "favicon",
        ".png",
        "assets/.svg",
    ] {
        assert!(
            matches!(
                validate_favicon_path(bad),
                Err(ConversionError::Invalid {
                    field: "favicon_path",
                    ..
                })
            ),
            "expected invalid favicon_path for {bad:?}"
        );
    }
}

#[test]
fn tracked_folders_and_target_folders_enforce_limits_and_uniqueness() {
    assert_eq!(normalize_folder_path("/repo/a/"), "/repo/a");
    assert_eq!(normalize_folder_path("/repo/a///"), "/repo/a");
    assert_eq!(normalize_folder_path("/"), "/");
    assert_eq!(normalize_folder_path("///"), "/");
    assert_eq!(normalize_folder_path("C:/repo/a/"), "C:/repo/a");
    assert_eq!(normalize_folder_path("C:/"), "C:/");
    assert_eq!(normalize_folder_path(r"C:\repo\a\"), r"C:\repo\a");
    assert_eq!(normalize_folder_path(r"C:\"), r"C:\");
    assert_eq!(normalize_folder_path(r"C:\\\"), r"C:\");

    assert_eq!(
        normalize_tracked_folder_name("/repo/backend", ""),
        "backend"
    );
    assert_eq!(
        normalize_tracked_folder_name("/repo/backend/", "   "),
        "backend"
    );
    assert_eq!(
        normalize_tracked_folder_name("/repo/backend", "  API Service  "),
        "API Service"
    );
    assert_eq!(normalize_tracked_folder_name("/", ""), "/");
    assert_eq!(
        normalize_tracked_folder_name(r"C:\work\backend\", ""),
        "backend"
    );
    assert_eq!(normalize_tracked_folder_name(r"C:\", ""), r"C:\");

    let max_path = format!("/{}", "a".repeat(MAX_TRACKED_FOLDER_PATH_BYTES - 1));
    assert_eq!(max_path.len(), MAX_TRACKED_FOLDER_PATH_BYTES);
    let max_name = "n".repeat(MAX_TRACKED_FOLDER_NAME_BYTES);
    assert_eq!(
        validate_tracked_folder(&tracked_folder(&max_path, &max_name)),
        Ok(())
    );
    assert_eq!(
        validate_tracked_folder(&tracked_folder("/repo/app", "")),
        Ok(())
    );
    assert_eq!(
        validate_tracked_folder(&tracked_folder("C:/work/repo", "repo")),
        Ok(())
    );
    assert_eq!(
        validate_tracked_folder(&tracked_folder(r"C:\work\repo", "repo")),
        Ok(())
    );
    assert_eq!(
        validate_tracked_folder(&tracked_folder(r"D:\", "root")),
        Ok(())
    );
    assert_eq!(
        validate_target_folders(&[r"C:\work\frontend".into(), "D:/work/backend".into()]),
        Ok(())
    );
    assert!(
        validate_tracked_folders(&[
            tracked_folder(r"C:\work\repo", "a"),
            tracked_folder(r"C:\work\repo\", "b"),
        ])
        .is_err()
    );

    let over_path = format!("/{}", "a".repeat(MAX_TRACKED_FOLDER_PATH_BYTES));
    assert_eq!(
        validate_tracked_folder(&tracked_folder(&over_path, "ok")),
        Err(ConversionError::AboveMaximum {
            field: "tracked_folders.path",
            value: (MAX_TRACKED_FOLDER_PATH_BYTES + 1) as u64,
            max: MAX_TRACKED_FOLDER_PATH_BYTES as u64,
        })
    );
    let over_name = "n".repeat(MAX_TRACKED_FOLDER_NAME_BYTES + 1);
    assert_eq!(
        validate_tracked_folder(&tracked_folder("/repo/app", &over_name)),
        Err(ConversionError::AboveMaximum {
            field: "tracked_folders.name",
            value: (MAX_TRACKED_FOLDER_NAME_BYTES + 1) as u64,
            max: MAX_TRACKED_FOLDER_NAME_BYTES as u64,
        })
    );
    assert_eq!(
        validate_tracked_folder(&tracked_folder("", "ok")),
        Err(ConversionError::Missing {
            field: "tracked_folders.path"
        })
    );
    for bad_path in [
        "relative/path",
        "./repo",
        "../repo",
        "/repo/../other",
        "/repo/./other",
        "/repo/..",
        "/repo\0/app",
        "/repo\n/app",
        r"\\?\C:\work\repo",
        "//?/C:/work/repo",
        r"\\.\C:\work\repo",
        "//./C:/work/repo",
        r"\\server\share\repo",
        r"C:relative\repo",
        r"C:\work\..\secret",
        r"C:\work\.\repo",
    ] {
        assert!(
            matches!(
                validate_tracked_folder(&tracked_folder(bad_path, "ok")),
                Err(ConversionError::Invalid {
                    field: "tracked_folders.path",
                    ..
                })
            ),
            "bad tracked folder path {bad_path:?}"
        );
    }
    assert!(
        matches!(
            validate_tracked_folder(&tracked_folder("/repo/app", "bad\nname")),
            Err(ConversionError::Invalid {
                field: "tracked_folders.name",
                ..
            })
        ),
        "control char in folder name must fail"
    );

    let exact_128: Vec<_> = (0..MAX_TRACKED_FOLDERS)
        .map(|i| tracked_folder(&format!("/repos/r{i}"), &format!("repo-{i}")))
        .collect();
    assert_eq!(validate_tracked_folders(&exact_128), Ok(()));

    let mut over_128 = exact_128.clone();
    over_128.push(tracked_folder("/repos/extra", "extra"));
    assert_eq!(
        validate_tracked_folders(&over_128),
        Err(ConversionError::AboveMaximum {
            field: "tracked_folders",
            value: (MAX_TRACKED_FOLDERS + 1) as u64,
            max: MAX_TRACKED_FOLDERS as u64,
        })
    );

    let dup_folders = vec![
        tracked_folder("/repos/app", "App"),
        tracked_folder("/repos/app/", "App Dup"),
    ];
    assert!(matches!(
        validate_tracked_folders(&dup_folders),
        Err(ConversionError::Invalid {
            field: "tracked_folders.path",
            ..
        })
    ));

    let target_128: Vec<String> = (0..MAX_MISSION_TARGET_FOLDERS)
        .map(|i| format!("/repos/t{i}"))
        .collect();
    assert_eq!(validate_target_folders(&[]), Ok(()));
    assert_eq!(validate_target_folders(&target_128), Ok(()));

    let mut target_129 = target_128;
    target_129.push("/repos/extra".into());
    assert_eq!(
        validate_target_folders(&target_129),
        Err(ConversionError::AboveMaximum {
            field: "target_folders",
            value: (MAX_MISSION_TARGET_FOLDERS + 1) as u64,
            max: MAX_MISSION_TARGET_FOLDERS as u64,
        })
    );
    assert!(validate_target_folders(&["".into()]).is_err());
    assert!(validate_target_folders(&["relative/dir".into()]).is_err());
    assert!(validate_target_folders(&["/repo/../secret".into()]).is_err());
    assert!(validate_target_folders(&["/repo/a".into(), "/repo/a/".into()]).is_err());
}

#[test]
fn project_settings_validation_and_prost_round_trip() {
    let settings = v1::ProjectSettings {
        icon: Some(lucide_icon("layers", "indigo")),
        favicon_path: "assets/favicon.svg".into(),
        archived: true,
        tracked_folders: vec![
            tracked_folder("/work/frontend", "Frontend"),
            tracked_folder("/work/backend", ""),
        ],
        ..Default::default()
    };
    assert_eq!(validate_project_settings(&settings), Ok(()));
    assert_eq!(
        validate_project_settings(&v1::ProjectSettings::default()),
        Ok(())
    );

    let bad_settings = v1::ProjectSettings {
        icon: Some(monogram_icon("TOOLONG", "blue")),
        ..settings.clone()
    };
    assert!(validate_project_settings(&bad_settings).is_err());

    let project = v1::Project {
        r#ref: Some(v1::Ref {
            kind: "project".into(),
            id: "proj-1".into(),
            revision: 3,
            environment_id: "env-1".into(),
        }),
        name: "Akort Monorepo".into(),
        workspace_ref: Some(v1::Ref {
            kind: "workspace".into(),
            id: "ws-1".into(),
            revision: 1,
            environment_id: "env-1".into(),
        }),
        created_at: Some(prost_types::Timestamp {
            seconds: 1_765_620_000,
            nanos: 0,
        }),
        settings: Some(settings),
    };
    let decoded_project =
        v1::Project::decode(project.encode_to_vec().as_slice()).expect("project decodes");
    assert_eq!(decoded_project, project);

    let event = v1::Event {
        event_id: "ev-project-1".into(),
        client_request_id: Some(akort_proto::new_request_id()),
        change: Some(v1::event::Change::Project(project.clone())),
    };
    let decoded_event = v1::Event::decode(event.encode_to_vec().as_slice()).expect("event decodes");
    assert_eq!(decoded_event, event);

    let mission = v1::Mission {
        project_id: "proj-1".into(),
        target_folders: vec!["/work/frontend".into(), "/work/backend".into()],
        ..Default::default()
    };
    let decoded_mission =
        v1::Mission::decode(mission.encode_to_vec().as_slice()).expect("mission decodes");
    assert_eq!(decoded_mission, mission);

    let create_mission = v1::CreateMissionRequest {
        goal: "Ship multirepo".into(),
        target_folders: vec!["/work/frontend".into()],
        ..Default::default()
    };
    let decoded_create =
        v1::CreateMissionRequest::decode(create_mission.encode_to_vec().as_slice())
            .expect("create_mission decodes");
    assert_eq!(decoded_create, create_mission);
}

#[test]
fn absolute_paths_are_recognised_for_both_platforms_on_any_host() {
    for path in ["/", "/srv/repo", r"C:\Users\dev", "c:/work", r"Z:\"] {
        assert!(is_absolute_folder_path(path), "{path}");
        assert!(is_valid_secret_path(path), "{path}");
    }
    for path in [
        "",
        "repo",
        "C:",
        "C:repo",
        r"\repo",
        r"\\server\share",
        r"\\?\C:\repo",
        "//?/C:/repo",
        r"\\.\pipe\x",
        "//./pipe/x",
    ] {
        assert!(!is_absolute_folder_path(path), "{path}");
        assert!(!is_valid_secret_path(path), "{path}");
    }
    assert!(!is_valid_secret_path("C:\\a\nb"));
}

#[test]
fn only_verbatim_drive_paths_lose_their_prefix() {
    for (path, plain) in [
        (r"\\?\C:\repo", r"C:\repo"),
        ("//?/c:/repo", "c:/repo"),
        (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
        (r"\\?\C:repo", r"\\?\C:repo"),
        ("//?//srv", "//?//srv"),
        (r"C:\repo", r"C:\repo"),
        ("/srv/repo", "/srv/repo"),
    ] {
        assert_eq!(strip_windows_verbatim_drive(path), plain);
    }
}

#[test]
fn memory_limits_validation_and_update_rules() {
    assert_eq!(validate_memory_limits(0, 0), Ok(()));
    assert_eq!(validate_memory_limits(MIN_MEMORY_LIMIT_MIB, 0), Ok(()));
    assert_eq!(
        validate_memory_limits(MIN_MEMORY_LIMIT_MIB, MIN_MEMORY_LIMIT_MIB),
        Ok(())
    );
    assert_eq!(validate_memory_limits(4096, 2048), Ok(()));

    assert_eq!(
        validate_memory_limits(0, 1),
        Err(ConversionError::Invalid {
            field: "memory_high_mib",
            reason: "requires memory_max_mib to be set",
        })
    );
    assert_eq!(
        validate_memory_limits(1023, 0),
        Err(ConversionError::BelowMinimum {
            field: "memory_max_mib",
            value: 1023,
            min: 1024,
        })
    );
    assert_eq!(
        validate_memory_limits(2048, 2049),
        Err(ConversionError::AboveMaximum {
            field: "memory_high_mib",
            value: 2049,
            max: 2048,
        })
    );

    let mut s = v1::ProjectSettings {
        memory_max_mib: 4096,
        memory_high_mib: 3072,
        ..Default::default()
    };
    assert_eq!(validate_project_settings(&s), Ok(()));
    apply_memory_limit_update(&mut s, Some(0), None);
    assert_eq!((s.memory_max_mib, s.memory_high_mib), (0, 0));

    s.memory_max_mib = 4096;
    s.memory_high_mib = 3072;
    apply_memory_limit_update(&mut s, Some(0), Some(1024));
    assert_eq!((s.memory_max_mib, s.memory_high_mib), (0, 1024));
    assert!(validate_project_settings(&s).is_err());
}
