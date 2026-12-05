use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use arboard::Clipboard;
use clap::{AppSettings, ArgGroup, Parser};
use keyring::Entry;
use serde::{Deserialize, Serialize};

const HELP_TEMPLATE: &str = r"{before-help}{bin} {version}
{author}

{about}

{usage-heading}
    {usage}

{all-args}{after-help}";

const ABOUT: &str = "retrvid (rid) lets you store and retrieve ids with a lookup name.

The ids are stored in your system keychain (macOS Keychain, Windows Credential Manager \
or the Secret Service on Linux). Only the id names are kept in a `toml` index file in \
your default data directory. You can change the location of this file by setting the \
`RETRVID_DATA` environment variable. See the project home page for more information.

Project home page: https://github.com/nextonesfaster/retrvid";

/// The keychain service name all ids are stored under.
const SERVICE: &str = "retrvid";

/// Name -> id pairs in plaintext, the format of the export file and of
/// pre-keychain data files.
type PlainIds = BTreeMap<String, String>;
type Error = Box<dyn std::error::Error>;

/// The on-disk index. It holds only the id names; the ids live in the keychain.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    #[serde(default)]
    names: BTreeSet<String>,
}

#[derive(Clone, Debug, Parser)]
#[clap(author, version, about, long_about = ABOUT)]
#[clap(settings(&[
    AppSettings::ArgRequiredElseHelp,
    AppSettings::DeriveDisplayOrder
]))]
#[clap(help_template(HELP_TEMPLATE))]
#[clap(group(
    ArgGroup::new("command")
        .multiple(false)
        .args(&["name", "list", "add", "remove", "export", "import"]),
))]
struct App {
    /// The name of the id to get.
    name: Option<String>,
    /// Print the id on the console.
    #[clap(short, long)]
    print: bool,
    /// Do not copy the id to the system clipboard.
    ///
    /// The id is copied to the system clipboard if this flag is not present.
    #[clap(short = 'C', long)]
    no_copy: bool,
    /// List all stored id names.
    #[clap(short, long)]
    list: bool,
    /// Add provided name and id to the database.
    #[clap(short, long, value_names = &["NAME", "ID"])]
    add: Option<Vec<String>>,
    /// Remove provided id (name) from the database.
    #[clap(short, long, value_name = "NAME")]
    remove: Option<String>,
    /// Export all names and ids in PLAINTEXT to a `toml` file (`-` for stdout).
    ///
    /// Use this to move your ids to another machine, then run `--import` there.
    /// The file is not encrypted: delete it once you are done with it.
    #[clap(short, long, value_name = "FILE")]
    export: Option<PathBuf>,
    /// Import names and ids from a file created with `--export`.
    ///
    /// Ids with a name that already exists are overwritten.
    #[clap(short, long, value_name = "FILE")]
    import: Option<PathBuf>,
    /// Print the path of the data file and exit.
    ///
    /// The data file holds the id names; set `RETRVID_DATA` to change its path.
    /// Cannot be used with any other argument.
    #[clap(long, exclusive = true)]
    data_path: bool,
}

fn data_path() -> Result<PathBuf, &'static str> {
    if let Ok(path) = env::var("RETRVID_DATA") {
        Ok(PathBuf::from(&path))
    } else {
        dirs_next::data_dir()
            .map(|h| h.join("retrvid/ids.toml"))
            .ok_or("unable to retrieve home directory path")
    }
}

/// Where the ids themselves are kept, so tests can swap the system keychain for an
/// in-memory store.
trait SecretStore {
    fn set(&self, name: &str, id: &str) -> Result<(), Error>;
    /// Returns `None` when there is no id with this name.
    fn get(&self, name: &str) -> Result<Option<String>, Error>;
    /// Returns `false` when there was no id with this name.
    fn delete(&self, name: &str) -> Result<bool, Error>;
}

/// The system keychain.
struct Keychain;

impl Keychain {
    fn entry(name: &str) -> Result<Entry, Error> {
        Entry::new(SERVICE, name)
            .map_err(|e| format!("unable to access the keychain: {}", e).into())
    }
}

impl SecretStore for Keychain {
    fn set(&self, name: &str, id: &str) -> Result<(), Error> {
        Ok(Self::entry(name)?.set_password(id)?)
    }

    fn get(&self, name: &str) -> Result<Option<String>, Error> {
        match Self::entry(name)?.get_password() {
            Ok(id) => Ok(Some(id)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn delete(&self, name: &str) -> Result<bool, Error> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

fn write_index<P: AsRef<Path>>(index: &Index, path: P) -> Result<(), Error> {
    fs::write(path, toml::to_string_pretty(index)?)?;
    Ok(())
}

/// Stores every id in the store and adds its name to the index.
///
/// The index is not written: the caller does that once every id is stored.
fn store_ids(store: &dyn SecretStore, index: &mut Index, ids: PlainIds) -> Result<(), Error> {
    for (name, id) in ids {
        store.set(&name, &id)?;
        index.names.insert(name);
    }
    Ok(())
}

/// Reads the index, creating it if missing.
///
/// A data file from before ids were kept in the keychain holds `name = "id"`
/// pairs. Such a file is migrated: its ids are moved to the store and the file is
/// rewritten as an index. If storing any id fails, the file is left untouched.
///
/// Returns the index and, if a migration happened, how many ids it moved.
fn get_index<P: AsRef<Path>>(
    store: &dyn SecretStore,
    path: P,
) -> Result<(Index, Option<usize>), Error> {
    let path = path.as_ref();
    if !path.exists() {
        fs::create_dir_all(path.parent().ok_or("invalid data path")?)?;
        let index = Index::default();
        write_index(&index, path)?;
        return Ok((index, None));
    }

    let data_str = fs::read_to_string(path)?;
    if let Ok(index) = toml::from_str::<Index>(&data_str) {
        return Ok((index, None));
    }

    let legacy: PlainIds = toml::from_str(&data_str)
        .map_err(|e| format!("unable to parse data file {}: {}", path.display(), e))?;
    let count = legacy.len();
    let mut index = Index::default();
    store_ids(store, &mut index, legacy)?;
    write_index(&index, path)?;

    Ok((index, Some(count)))
}

fn add_id<P: AsRef<Path>>(
    store: &dyn SecretStore,
    mut index: Index,
    path: P,
    name: String,
    id: &str,
) -> Result<(), Error> {
    store.set(&name, id)?;
    index.names.insert(name);
    write_index(&index, path)
}

/// Returns `false` when there was no id with this name.
fn remove_id<P: AsRef<Path>>(
    store: &dyn SecretStore,
    mut index: Index,
    path: P,
    name: &str,
) -> Result<bool, Error> {
    if !index.names.remove(name) {
        return Ok(false);
    }
    // if it is already gone from the store, still drop it from the index
    store.delete(name)?;
    write_index(&index, path)?;
    Ok(true)
}

fn get_id(store: &dyn SecretStore, index: &Index, name: &str) -> Result<String, Error> {
    if !index.names.contains(name) {
        return Err(format!("id `{}` not found", name).into());
    }
    store.get(name)?.ok_or_else(|| {
        format!(
            "id `{}` is listed but missing from the keychain; add it again or remove it",
            name
        )
        .into()
    })
}

/// Returns every name and id, in plaintext, in the export file format.
fn export_ids(store: &dyn SecretStore, index: &Index) -> Result<(String, usize), Error> {
    let mut ids = PlainIds::new();
    for name in &index.names {
        ids.insert(name.clone(), get_id(store, index, name)?);
    }
    Ok((toml::to_string_pretty(&ids)?, ids.len()))
}

/// Creates a new file readable only by its owner. Fails if the file exists, so an
/// export never overwrites anything.
fn create_private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn write_export(path: &Path, contents: &str) -> Result<(), Error> {
    create_private_file(path)
        .map_err(|e| format!("unable to create {}: {}", path.display(), e))?
        .write_all(contents.as_bytes())?;
    Ok(())
}

/// Returns how many ids were imported.
fn import_ids<P: AsRef<Path>>(
    store: &dyn SecretStore,
    mut index: Index,
    path: P,
    file: &Path,
) -> Result<usize, Error> {
    let ids: PlainIds = toml::from_str(&fs::read_to_string(file)?)
        .map_err(|e| format!("unable to parse {}: {}", file.display(), e))?;
    let count = ids.len();

    let result = store_ids(store, &mut index, ids);
    // save the names stored so far even if a later one failed
    write_index(&index, path)?;
    result?;

    Ok(count)
}

fn run() -> Result<(), Error> {
    let app = App::parse();
    let store = &Keychain;

    let data_path = data_path()?;

    if app.data_path {
        println!("{}", data_path.display());
        return Ok(());
    }

    let (index, migrated) = get_index(store, &data_path)?;
    if let Some(count) = migrated {
        eprintln!(
            "migrated {} id(s) from {} to the system keychain",
            count,
            data_path.display()
        );
    }

    if app.list {
        if index.names.is_empty() {
            println!("no ids found");
        }
        for name in index.names {
            println!("{}", name);
        }
    } else if let Some(mut add) = app.add {
        if add.len() != 2 {
            return Err("name and/or id to add not specified".into());
        }
        let id = add.pop().unwrap_or_default();
        let name = add.pop().unwrap_or_default();
        add_id(store, index, &data_path, name.clone(), &id)?;
        println!("added id with name {}", name);
    } else if let Some(name) = app.remove {
        if remove_id(store, index, &data_path, &name)? {
            println!("removed id with name {}", name);
        } else {
            println!("no id with name {} found", name);
        }
    } else if let Some(path) = app.export {
        let (contents, count) = export_ids(store, &index)?;
        if path.as_os_str() == "-" {
            io::stdout().write_all(contents.as_bytes())?;
        } else {
            write_export(&path, &contents)?;
            eprintln!(
                "exported {} id(s) to {}\nwarning: this file holds your ids in plaintext; delete it when you are done",
                count,
                path.display()
            );
        }
    } else if let Some(file) = app.import {
        let count = import_ids(store, index, &data_path, &file)?;
        println!("imported {} id(s) from {}", count, file.display());
    } else {
        let name = app.name.ok_or("no id name specified")?;
        let id = get_id(store, &index, &name)?;

        if app.print {
            println!("{}", id);
        }

        if !app.no_copy {
            let mut clipboard = Clipboard::new()?;
            clipboard.set_text(id)?;
            println!("copied id to the clipboard");
        }
    }

    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap};

    use clap::CommandFactory;
    use tempfile::TempDir;

    use super::*;

    /// An in-memory store. Setting the id named `fail_on` fails, to test errors.
    #[derive(Default)]
    struct MemoryStore {
        ids: RefCell<HashMap<String, String>>,
        fail_on: Option<&'static str>,
    }

    impl MemoryStore {
        fn failing_on(name: &'static str) -> Self {
            Self {
                fail_on: Some(name),
                ..Self::default()
            }
        }

        fn id(&self, name: &str) -> Option<String> {
            self.ids.borrow().get(name).cloned()
        }
    }

    impl SecretStore for MemoryStore {
        fn set(&self, name: &str, id: &str) -> Result<(), Error> {
            if self.fail_on == Some(name) {
                return Err("store failure".into());
            }
            self.ids.borrow_mut().insert(name.into(), id.into());
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<String>, Error> {
            Ok(self.id(name))
        }

        fn delete(&self, name: &str) -> Result<bool, Error> {
            Ok(self.ids.borrow_mut().remove(name).is_some())
        }
    }

    fn data_file(dir: &TempDir) -> PathBuf {
        dir.path().join("retrvid/ids.toml")
    }

    fn names(index: &Index) -> Vec<&str> {
        index.names.iter().map(String::as_str).collect()
    }

    /// Writes `contents` to the data file and loads it.
    fn load(store: &MemoryStore, contents: &str) -> (TempDir, PathBuf, Index, Option<usize>) {
        let dir = TempDir::new().unwrap();
        let path = data_file(&dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        let (index, migrated) = get_index(store, &path).unwrap();
        (dir, path, index, migrated)
    }

    #[test]
    fn cli_definition_is_valid() {
        App::command().debug_assert();
    }

    #[test]
    fn cli_rejects_two_commands_at_once() {
        assert!(App::try_parse_from(["rid", "-l", "-r", "a"]).is_err());
        assert!(App::try_parse_from(["rid", "-e", "out.toml", "-i", "in.toml"]).is_err());
    }

    #[test]
    fn cli_data_path_must_be_used_alone() {
        assert!(App::try_parse_from(["rid", "--data-path"]).unwrap().data_path);
        for other in [
            &["-l"][..],
            &["name"],
            &["-p"],
            &["-C"],
            &["-a", "n", "id"],
            &["-r", "n"],
            &["-e", "-"],
            &["-i", "f"],
        ] {
            let args = ["rid", "--data-path"].iter().chain(other);
            assert!(
                App::try_parse_from(args).is_err(),
                "--data-path accepted with {:?}",
                other
            );
        }
    }

    #[test]
    fn missing_data_file_is_created_empty() {
        let dir = TempDir::new().unwrap();
        let path = data_file(&dir);

        let (index, migrated) = get_index(&MemoryStore::default(), &path).unwrap();

        assert!(index.names.is_empty());
        assert_eq!(migrated, None);
        let (reread, _) = get_index(&MemoryStore::default(), &path).unwrap();
        assert!(reread.names.is_empty());
    }

    #[test]
    fn index_file_is_read_without_migrating() {
        let store = MemoryStore::default();
        let (_dir, _, index, migrated) = load(&store, "names = [\"a\", \"b\"]\n");

        assert_eq!(names(&index), ["a", "b"]);
        assert_eq!(migrated, None);
        assert!(store.ids.borrow().is_empty());
    }

    #[test]
    fn legacy_file_is_migrated_to_the_store() {
        let store = MemoryStore::default();
        let (_dir, path, index, migrated) = load(&store, "a = \"id-a\"\nb = \"id-b\"\n");

        assert_eq!(migrated, Some(2));
        assert_eq!(names(&index), ["a", "b"]);
        assert_eq!(store.id("a").as_deref(), Some("id-a"));
        assert_eq!(store.id("b").as_deref(), Some("id-b"));

        let rewritten = fs::read_to_string(&path).unwrap();
        assert!(!rewritten.contains("id-a"), "ids left in {}", rewritten);
        let (_, migrated_again) = get_index(&store, &path).unwrap();
        assert_eq!(migrated_again, None);
    }

    #[test]
    fn legacy_id_called_names_is_migrated() {
        // `names = "..."` is a legacy id, not an index: its value is not an array
        let store = MemoryStore::default();
        let (_dir, _, index, migrated) = load(&store, "names = \"id\"\n");

        assert_eq!(migrated, Some(1));
        assert_eq!(names(&index), ["names"]);
        assert_eq!(store.id("names").as_deref(), Some("id"));
    }

    #[test]
    fn failed_migration_leaves_legacy_file_untouched() {
        let dir = TempDir::new().unwrap();
        let path = data_file(&dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = "a = \"id-a\"\nb = \"id-b\"\n";
        fs::write(&path, legacy).unwrap();

        assert!(get_index(&MemoryStore::failing_on("b"), &path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
    }

    #[test]
    fn unparseable_data_file_is_an_error() {
        let dir = TempDir::new().unwrap();
        let path = data_file(&dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "a = 1\n").unwrap();

        let err = get_index(&MemoryStore::default(), &path).unwrap_err();
        assert!(err.to_string().contains("unable to parse data file"));
    }

    #[test]
    fn add_get_and_remove() {
        let store = MemoryStore::default();
        let (_dir, path, index, _) = load(&store, "");

        add_id(&store, index, &path, "a".into(), "id-a").unwrap();
        let (index, _) = get_index(&store, &path).unwrap();
        assert_eq!(names(&index), ["a"]);
        assert_eq!(get_id(&store, &index, "a").unwrap(), "id-a");
        assert!(!fs::read_to_string(&path).unwrap().contains("id-a"));

        assert!(remove_id(&store, index, &path, "a").unwrap());
        let (index, _) = get_index(&store, &path).unwrap();
        assert!(index.names.is_empty());
        assert_eq!(store.id("a"), None);
    }

    #[test]
    fn adding_an_existing_name_replaces_its_id() {
        let store = MemoryStore::default();
        let (_dir, path, index, _) = load(&store, "");

        add_id(&store, index, &path, "a".into(), "old").unwrap();
        let (index, _) = get_index(&store, &path).unwrap();
        add_id(&store, index, &path, "a".into(), "new").unwrap();

        let (index, _) = get_index(&store, &path).unwrap();
        assert_eq!(names(&index), ["a"]);
        assert_eq!(get_id(&store, &index, "a").unwrap(), "new");
    }

    #[test]
    fn removing_an_unknown_name_changes_nothing() {
        let store = MemoryStore::default();
        let (_dir, path, index, _) = load(&store, "names = [\"a\"]\n");

        assert!(!remove_id(&store, index, &path, "b").unwrap());
        assert_eq!(names(&get_index(&store, &path).unwrap().0), ["a"]);
    }

    #[test]
    fn removing_a_name_missing_from_the_store_drops_it_from_the_index() {
        let store = MemoryStore::default();
        let (_dir, path, index, _) = load(&store, "names = [\"a\"]\n");

        assert!(remove_id(&store, index, &path, "a").unwrap());
        assert!(get_index(&store, &path).unwrap().0.names.is_empty());
    }

    #[test]
    fn get_reports_unknown_and_missing_ids() {
        let store = MemoryStore::default();
        let (_dir, _, index, _) = load(&store, "names = [\"listed\"]\n");

        let unknown = get_id(&store, &index, "other").unwrap_err();
        assert_eq!(unknown.to_string(), "id `other` not found");
        let missing = get_id(&store, &index, "listed").unwrap_err();
        assert!(missing.to_string().contains("missing from the keychain"));
    }

    #[test]
    fn export_then_import_round_trips() {
        let source = MemoryStore::default();
        let (dir, _, index, _) = load(&source, "a = \"id-a\"\nb = \"id = \\\"quoted\\\"\"\n");

        let (contents, count) = export_ids(&source, &index).unwrap();
        assert_eq!(count, 2);
        let export = dir.path().join("export.toml");
        write_export(&export, &contents).unwrap();

        let target = MemoryStore::default();
        let (_dir, path, index, _) = load(&target, "names = [\"c\"]\n");
        assert_eq!(import_ids(&target, index, &path, &export).unwrap(), 2);

        let (index, _) = get_index(&target, &path).unwrap();
        assert_eq!(names(&index), ["a", "b", "c"]);
        assert_eq!(target.id("a").as_deref(), Some("id-a"));
        assert_eq!(target.id("b").as_deref(), Some("id = \"quoted\""));
    }

    #[test]
    fn export_fails_if_an_id_is_missing() {
        let store = MemoryStore::default();
        let (_dir, _, index, _) = load(&store, "names = [\"a\"]\n");

        assert!(export_ids(&store, &index).is_err());
    }

    #[test]
    fn export_never_overwrites_a_file() {
        let dir = TempDir::new().unwrap();
        let export = dir.path().join("export.toml");
        fs::write(&export, "keep me").unwrap();

        assert!(write_export(&export, "a = \"id\"\n").is_err());
        assert_eq!(fs::read_to_string(&export).unwrap(), "keep me");
    }

    #[cfg(unix)]
    #[test]
    fn export_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let export = dir.path().join("export.toml");
        write_export(&export, "a = \"id\"\n").unwrap();

        let mode = fs::metadata(&export).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn failed_import_keeps_the_names_already_stored() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("import.toml");
        fs::write(&file, "a = \"id-a\"\nb = \"id-b\"\n").unwrap();

        let store = MemoryStore::failing_on("b");
        let (_dir, path, index, _) = load(&store, "");
        assert!(import_ids(&store, index, &path, &file).is_err());

        let (index, _) = get_index(&store, &path).unwrap();
        assert_eq!(names(&index), ["a"]);
    }
}
