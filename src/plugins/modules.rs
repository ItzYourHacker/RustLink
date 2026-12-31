use std::path::{Path, PathBuf};

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{Ctx, Error, Function, Module, Object};
use serde_json::Value;
use url::Url;

use crate::config::script::{has_module_syntax, strip_types};
use crate::js;

const BUILT_IN: &[&str] = &[
    "events",
    "stream",
    "stream/promises",
    "fs",
    "fs/promises",
    "path",
    "path/posix",
    "process",
    "child_process",
    "crypto",
    "http",
    "https",
    "util",
    "url",
    "os",
    "buffer",
    "timers",
    "timers/promises",
    "module",
    "cloudflared",
];
const ENDINGS: &[&str] = &["", ".js", ".json", ".ts", ".mjs", ".cjs", ".mts"];
const CONDITIONS: &[&str] = &["import", "node", "require", "default"];

pub struct Files;

fn split(name: &str) -> (&Path, &str) {
    let at = name.find('?').unwrap_or(name.len());
    (Path::new(&name[..at]), &name[at..])
}

fn package(folder: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(folder.join("package.json")).ok()?).ok()
}

fn file_at(path: &Path) -> Option<PathBuf> {
    let with = |ending: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(ending);
        Some(PathBuf::from(name)).filter(|path| path.is_file())
    };
    ENDINGS.iter().find_map(|ending| with(ending)).or_else(|| {
        let main = package(path).and_then(|about| about["main"].as_str().map(|main| path.join(main)));
        main.and_then(|main| file_at(&main)).or_else(|| {
            let index = path.join("index");
            path.is_dir().then(|| file_at(&index)).flatten()
        })
    })
}

fn chosen(entry: &Value) -> Option<&str> {
    match entry {
        Value::String(path) => Some(path),
        Value::Array(list) => list.iter().find_map(chosen),
        Value::Object(map) => CONDITIONS.iter().find_map(|name| map.get(*name).and_then(chosen)),
        _ => None,
    }
}

fn exported(exports: &Value, wanted: &str) -> Option<String> {
    let has_paths = exports.as_object().is_some_and(|map| map.keys().any(|key| key.starts_with('.')));
    if !has_paths {
        return (wanted == ".").then(|| chosen(exports).map(str::to_owned)).flatten();
    }
    let map = exports.as_object()?;
    map.get(wanted).and_then(chosen).map(str::to_owned).or_else(|| {
        map.iter().find_map(|(pattern, entry)| {
            let (start, end) = pattern.split_once('*')?;
            let middle = wanted.strip_prefix(start)?.strip_suffix(end)?;
            Some(chosen(entry)?.replace('*', middle))
        })
    })
}

fn in_packages(folder: &Path, name: &str) -> Option<PathBuf> {
    let depth = if name.starts_with('@') { 2 } else { 1 };
    let cut = name.match_indices('/').nth(depth - 1).map_or(name.len(), |(at, _)| at);
    let (package_name, rest) = name.split_at(cut);
    folder.ancestors().find_map(|parent| {
        let home = parent.join("node_modules").join(package_name);
        let exports = package(&home).map(|about| about["exports"].clone()).unwrap_or_default();
        if js::truthy(&exports) {
            return exported(&exports, &format!(".{rest}")).and_then(|path| file_at(&home.join(path)));
        }
        file_at(&home.join(rest.trim_start_matches('/')))
    })
}

pub fn find(base: String, name: String) -> Option<String> {
    let plain = name.strip_prefix("node:").unwrap_or(&name);
    if BUILT_IN.contains(&plain) {
        return Some(format!("node:{plain}"));
    }
    let (file, context) = split(&base);
    let address = Url::parse(&name).ok().filter(|url| url.scheme() == "file").and_then(|url| url.to_file_path().ok());
    let folder = file.parent().unwrap_or(Path::new("/"));
    let (wanted, own) = split(&name);
    let found = if let Some(path) = address {
        file_at(&path)
    } else if wanted.is_absolute() || name.starts_with('.') {
        file_at(&folder.join(wanted))
    } else {
        in_packages(folder, &name)
    };
    let context = if own.is_empty() { context } else { own };
    let found = found.and_then(|path| path.canonicalize().ok());
    found.map(|path| format!("{}{context}", path.to_string_lossy()))
}

fn is_typed(path: &Path) -> bool {
    matches!(path.extension().and_then(|ending| ending.to_str()), Some("ts" | "mts" | "cts"))
}

fn read(path: &Path) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
    if is_typed(path) { strip_types(path, &text) } else { Ok(text) }
}

pub fn plain_source(name: String) -> rquickjs::Result<String> {
    read(split(&name).0).map_err(|reason| Error::new_loading_message(name, reason))
}

fn is_module(path: &Path, source: &str) -> bool {
    match path.extension().and_then(|ending| ending.to_str()) {
        Some("mjs" | "mts" | "ts") => true,
        Some("cjs" | "cts" | "json") => false,
        _ => {
            let about = path.ancestors().skip(1).find_map(package);
            match about.as_ref().and_then(|about| about["type"].as_str()) {
                Some(kind) => kind == "module",
                None => has_module_syntax(path, source),
            }
        }
    }
}

fn wrapped<'js>(value: rquickjs::Value<'js>, found: &str) -> rquickjs::Result<String> {
    let mut source = format!("const whole = {found}\nexport default whole\n");
    let names = value.as_object().map(|object| object.keys::<String>().collect::<Result<Vec<_>, _>>());
    for (at, name) in names.transpose()?.unwrap_or_default().iter().enumerate() {
        let plain = name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$');
        if plain && name != "default" {
            source.push_str(&format!("const v{at} = whole[\"{name}\"]\nexport {{ v{at} as {name} }}\n"));
        }
    }
    Ok(source)
}

impl Resolver for Files {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        find(base.to_owned(), name.to_owned()).ok_or_else(|| Error::new_resolving(base, name))
    }
}

impl Loader for Files {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        if let Some(plain) = name.strip_prefix("node:") {
            let modules: Object<'js> = ctx.globals().get("__modules")?;
            let source = wrapped(modules.get(plain)?, &format!("globalThis.__modules[\"{plain}\"]"))?;
            return Module::declare(ctx.clone(), name, source);
        }
        let path = split(name).0;
        let source = read(path).map_err(|reason| Error::new_loading_message(name, reason))?;
        if !is_module(path, &source) {
            let load: Function<'js> = ctx.globals().get("__load")?;
            let quoted = Value::from(name).to_string();
            let source = wrapped(load.call((name,))?, &format!("globalThis.__load({quoted})"))?;
            return Module::declare(ctx.clone(), name, source);
        }
        let module = Module::declare(ctx.clone(), name, source)?;
        let about = module.meta()?;
        about.set("url", Url::from_file_path(path).map(String::from).unwrap_or_default())?;
        about.set("filename", path.to_string_lossy().as_ref())?;
        about.set("dirname", path.parent().map(|folder| folder.to_string_lossy()).unwrap_or_default().as_ref())?;
        Ok(module)
    }
}
