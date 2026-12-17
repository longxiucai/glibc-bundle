use glibc_bundle::{
    appimage_build, appimage_runtime_for_machine, build, detect_machine, embedded_runtime, host_machine, is_bundle,
    load_env, resolve_runtime, run, run_any, run_self, EM_AARCH64, EM_X86_64,
};
use std::env;
use std::process;

fn main() {
    if is_bundle(&env::current_exe().unwrap_or_default()) {
        run_self();
    }
    let arguments = env::args().skip(1).collect::<Vec<_>>();
    if arguments.first().map(String::as_str) == Some("-h") || arguments.first().map(String::as_str) == Some("--help") {
        eprintln!("usage: glibc-bundle <program|appimage|bundle> [args...] | glibc-bundle build <program> <output.bundle> | glibc-bundle appimage <appimage> <output.bundle> | glibc-bundle run <bundle> [args...]");
        process::exit(0);
    }
    let values = match load_env() {
        Ok(values) => values,
        Err(error) => {
            eprintln!("error: {error}");
            process::exit(1);
        }
    };
    let runtime = resolve_runtime(
        &values,
        "GLIBC_BUNDLE_RUNTIME",
        "env/runtime/ubuntu-24.04-x86_64",
        embedded_runtime(EM_X86_64),
        "x86_64",
    );
    let result = match arguments.first().map(String::as_str) {
        Some("build") if arguments.len() == 3 => {
            let cwd = env::current_dir().unwrap();
            let program = cwd.join(&arguments[1]);
            let selected_runtime = match detect_machine(&program) {
                Ok(EM_X86_64) => runtime.clone(),
                Ok(EM_AARCH64) => resolve_runtime(
                    &values,
                    "GLIBC_BUNDLE_RUNTIME_AARCH64",
                    "env/runtime/ubuntu-24.04-aarch64",
                    embedded_runtime(EM_AARCH64),
                    "aarch64",
                ),
                _ => runtime.clone(),
            };
            build(&selected_runtime, &program, &cwd.join(&arguments[2]))
        }
        Some("appimage") if arguments.len() == 3 => {
            let cwd = env::current_dir().unwrap();
            /*
             * 这里解析的是“解包用的运行时”，它必须能在当前机器上执行，所以按宿主架构
             * 选。打进 bundle 的 glibc 由 appimage_build 内部再按入口二进制架构另选。
             */
            let resolved = appimage_runtime_for_machine(&values, host_machine());
            appimage_build(&resolved, &cwd.join(&arguments[1]), &cwd.join(&arguments[2]))
        }
        Some("run") if arguments.len() >= 2 => {
            let cwd = env::current_dir().unwrap();
            run(&cwd.join(&arguments[1]), &arguments[2..])
        }
        _ if !arguments.is_empty() => {
            let cwd = env::current_dir().unwrap();
            run_any(&runtime, None, None, &cwd.join(&arguments[0]), &arguments[1..])
        }
        _ => {
            eprintln!("usage: glibc-bundle <program|appimage|bundle> [args...] | glibc-bundle build <program> <output.bundle> | glibc-bundle appimage <appimage> <output.bundle> | glibc-bundle run <bundle> [args...]");
            process::exit(2)
        }
    };
    if let Err(error) = result {
        eprintln!("error: {error}");
        process::exit(1);
    }
}
