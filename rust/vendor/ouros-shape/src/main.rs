use ouros_shape::render::{bar_scene, png, workspace_scene, Theme};
use ouros_shape::{handle, ShapeFamily};
use std::{env, fs, path::PathBuf, process::ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("tokens") => {
            let input = args
                .get(1)
                .map(|family| format!(r#"{{"family":"{family}"}}"#))
                .unwrap_or_default();
            println!("{}", serde_json::to_string_pretty(&handle(&input)).unwrap());
            ExitCode::SUCCESS
        }
        Some("render") if args.len() >= 2 => {
            let dir = PathBuf::from(&args[1]);
            let scale = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(2.0);
            if let Err(error) = fs::create_dir_all(&dir) {
                eprintln!("{}: {error}", dir.display());
                return ExitCode::FAILURE;
            }
            for family in ShapeFamily::ALL {
                for theme in Theme::ALL {
                    for (name, scene) in [
                        ("bar", bar_scene(family, theme)),
                        ("workspace", workspace_scene(family, theme)),
                    ] {
                        let file =
                            dir.join(format!("{name}-{}-{}.png", family.as_str(), theme.as_str()));
                        let Some(bytes) = png(&scene, scale) else {
                            eprintln!("{}: render failed", file.display());
                            return ExitCode::FAILURE;
                        };
                        if let Err(error) = fs::write(&file, bytes) {
                            eprintln!("{}: {error}", file.display());
                            return ExitCode::FAILURE;
                        }
                        println!("{}", file.display());
                    }
                }
            }
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!(
                "usage: ouros-shape tokens [rounded|squared] | ouros-shape render <dir> [scale]"
            );
            ExitCode::from(2)
        }
    }
}
