// SPDX-License-Identifier: MIT
//! Android model selection from a version-specific root or a local export.
use crate::{
    AbDownloadManifest, AbRecord, CdnClient, Finished, Platform, downloader::MODEL_API, ui, unity,
    utils,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

type Catalog = BTreeMap<String, AbRecord>;

fn forms(text: &str) -> Result<BTreeSet<String>> {
    let mut wanted = BTreeSet::new();
    for line in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let parts: Vec<_> = line.split_whitespace().collect();
        let [id, "form", form] = parts[..] else {
            bail!("invalid checklist entry: {line}")
        };
        let id = id
            .strip_prefix('#')
            .context("expected #NUMBER")?
            .parse::<u16>()?;
        let form = form.parse::<u8>()?;
        ensure!(
            (1..=9999).contains(&id) && form <= 99,
            "invalid entry: {line}"
        );
        let name = format!("pokemons/pm{id:04}_{form:02}_00");
        wanted.insert(format!("{name}_rare"));
        wanted.insert(name);
    }
    ensure!(!wanted.is_empty(), "empty checklist");
    Ok(wanted)
}

fn select(catalog: &Catalog, wanted: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut by_name: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for (key, record) in catalog {
        by_name.entry(record.bundle()).or_default().push(key);
    }
    let mut todo = Vec::new();
    let mut missing = Vec::new();
    for name in wanted {
        if let Some(paths) = by_name.get(name.as_str()) {
            todo.extend(paths.iter().copied().cloned());
        } else {
            missing.push(name.as_str());
        }
    }
    ensure!(
        missing.is_empty(),
        "manifest lacks {}/{} requested bundles, including {}",
        missing.len(),
        wanted.len(),
        missing
            .iter()
            .take(4)
            .copied()
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut selected = BTreeSet::new();
    while let Some(key) = todo.pop() {
        if !selected.insert(key.clone()) {
            continue;
        }
        let r = &catalog[&key];
        for dep in &r.all_dependencies {
            let local = format!("{}/{dep}", r.project());
            if catalog.contains_key(&local) {
                todo.push(local);
            } else if catalog.contains_key(dep) {
                todo.push(dep.clone());
            } else {
                let paths = by_name
                    .get(dep.as_str())
                    .with_context(|| format!("missing dependency {dep} for {key}"))?;
                ensure!(paths.len() == 1, "ambiguous dependency {dep} for {key}");
                let path = paths[0];
                todo.push(path.clone());
            }
        }
    }
    Ok(selected)
}

enum Source<'a> {
    Remote(CdnClient),
    Local(&'a Path),
}

impl Source<'_> {
    fn bundle(&self, key: &str, r: &AbRecord) -> Result<Vec<u8>> {
        let bytes = match self {
            Self::Local(dir) => {
                let exported = dir.join(format!("{key}.unity3d"));
                if exported.is_file() {
                    return Ok(fs::read(exported)?);
                }
                fs::read(dir.join(key)).with_context(|| format!("missing local bundle {key}"))?
            }
            Self::Remote(cdn) => cdn
                .download_file(key)
                .with_context(|| format!("missing {key}"))?,
        };
        // `mtshaders` is a shared global bundle. Older cached project
        // manifests can carry its old size while the runtime model domain
        // serves a newer revision. UnityFS validation below remains strict.
        ensure!(
            r.bundle() == "mtshaders" || r.size <= 0 || bytes.len() as i64 == r.size,
            "wrong file size for {key}"
        );
        Ok(r.unpack(&bytes)?.into_owned())
    }
}

fn records(data: &[u8]) -> Result<Vec<AbRecord>> {
    // A raw Deflate manifest may have 0x7b as the low byte of its length.
    let manifest =
        if data.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{') && !data.contains(&0) {
            serde_json::from_slice::<AbDownloadManifest>(data)?
        } else {
            AbDownloadManifest::parse(data)?
        };
    manifest.records.context("manifest contains no records")
}

fn catalog(src: &Source, root: &[u8]) -> Result<Catalog> {
    let mut pending = records(root)?;
    let mut all = Catalog::new();
    while let Some(r) = pending.pop() {
        let key = format!("{}/{}", r.project(), r.bundle());
        ensure!(
            !r.project().contains('/')
                && key.split('/').all(|part| !matches!(part, "" | "." | "..")
                    && !part.contains(['\\', ':'])
                    && !part.chars().any(char::is_control)),
            "invalid model path"
        );
        if let Some(old) = all.get(&key) {
            ensure!(
                old.state_key() == r.state_key(),
                "conflicting records for {key}"
            );
            continue;
        }
        if r.bundle().starts_with("projects/") {
            let data = src.bundle(&key, &r)?;
            let stem = utils::file_name_without_extension(r.bundle());
            let sub = unity::manifest(&data, &stem)?
                .with_context(|| format!("missing manifest in {key}"))?;
            pending.extend(records(&sub)?);
        }
        all.insert(key, r);
    }
    Ok(all)
}

fn public_base(base: &str) -> Result<CdnClient> {
    let base = base.trim_end_matches('/');
    let uri = base.parse::<ureq::http::Uri>()?;
    ensure!(
        uri.scheme_str() == Some("https")
            && uri.host().is_some()
            && !base.contains(['@', '?', '#']),
        "expected public HTTPS model base without credentials"
    );
    Ok(CdnClient::new(base))
}

/// Platform directory below a model domain.
fn platform_dir(platform: Platform) -> &'static str {
    match platform {
        Platform::Android => "Android",
        Platform::Ios => "iOS",
    }
}

/// Root manifest URL below a model domain.
fn default_root(domain: &str, platform: Platform) -> String {
    format!(
        "{}/{}/Adapter.bin",
        domain.trim_end_matches('/'),
        platform_dir(platform)
    )
}

pub fn download(
    root: Option<&str>,
    list: &str,
    model_base: Option<&str>,
    model_domain: Option<&str>,
    platform: Platform,
) -> Result<()> {
    let wanted = forms(&fs::read_to_string(list)?)?;
    // Without a manifest, the root comes from the model domain.
    let (root, model_domain) = match root {
        Some(root) => (root.to_owned(), model_domain),
        None => {
            ensure!(
                model_base.is_none(),
                "--model-base requires a local manifest"
            );
            (
                default_root(model_domain.unwrap_or(MODEL_API), platform),
                None,
            )
        }
    };
    let root = root.as_str();
    let (src, data) = if root.starts_with("https://") {
        let (base, name) = root
            .rsplit_once('/')
            .context("expected a full manifest URL")?;
        ensure!(
            base.len() > 8 && name.ends_with(".bin") && !root.contains(['@', '?', '#']),
            "expected a public HTTPS .bin URL without credentials"
        );
        ensure!(
            model_base.is_none() && model_domain.is_none(),
            "model base options require a local manifest"
        );
        let cdn = public_base(base)?;
        let data = cdn.download_file(name).context("cannot read model root")?;
        (Source::Remote(cdn), data)
    } else {
        let path = Path::new(root);
        let base = match (model_base, model_domain) {
            (None, None) => None,
            (Some(base), None) => Some(public_base(base)?),
            (None, Some(domain)) => Some(public_base(&format!(
                "{}/{}",
                domain.trim_end_matches('/'),
                platform_dir(platform)
            ))?),
            (Some(_), Some(_)) => bail!("use only one of --model-base and --model-domain"),
        };
        (
            match base {
                Some(base) => Source::Remote(base),
                None => Source::Local(path.parent().context("expected a local manifest")?),
            },
            fs::read(path)?,
        )
    };
    let all = catalog(&src, &data)?;
    let keys = select(&all, &wanted)?;
    let done = Finished::open(&utils::state_path(platform, "mitake"), utils::output_dir())?;
    ui::add_total(keys.len());
    let mut failed = Vec::new();
    for key in keys {
        let r = &all[&key];
        let state = r.state_key();
        if !done.is_complete(&state) {
            let data = match src.bundle(&key, r) {
                Ok(data) => data,
                Err(err) => {
                    if failed.len() < 4 {
                        eprintln!("{key}: {err:#}");
                    }
                    failed.push(key);
                    if let Source::Remote(cdn) = &src {
                        crate::check_up(cdn)?;
                    }
                    continue;
                }
            };
            ensure!(data.starts_with(b"UnityFS\0"), "invalid Unity bundle {key}");
            let path = r.path(platform)?;
            if utils::write_if_changed(&path, &data)? {
                ui::file_written();
            }
            done.add(&state, &[(path, data.len() as u64)])?;
        }
        ui::tick();
    }
    let missing_models = failed.iter().filter(|k| k.contains("/pokemons/pm")).count();
    ensure!(
        failed.is_empty(),
        "{} models and {} dependencies unavailable. Successfully written files can be resumed.",
        missing_models,
        failed.len() - missing_models
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn requests_pairs_and_rejects_empty_or_malformed_lists() {
        assert_eq!(
            forms("#26 form 51\n#26 form 51").unwrap(),
            BTreeSet::from([
                "pokemons/pm0026_51_00".into(),
                "pokemons/pm0026_51_00_rare".into()
            ])
        );
        for bad in ["", "26 51", "#26 form 100", "#0 form 01"] {
            assert!(forms(bad).is_err());
        }
    }

    #[test]
    fn resolves_shared_dependencies_and_refuses_partial_pairs() {
        let wanted = forms("#26 form 51").unwrap();
        let mut c = Catalog::new();
        for name in &wanted {
            c.insert(
                format!("18/{name}"),
                AbRecord {
                    project_name: Some("18".into()),
                    asset_bundle_name: Some(name.clone()),
                    all_dependencies: vec!["shared".into()],
                    ..Default::default()
                },
            );
        }
        assert!(select(&c, &wanted).is_err());
        c.insert(
            "Adapter/shared".into(),
            AbRecord {
                project_name: Some("Adapter".into()),
                asset_bundle_name: Some("shared".into()),
                ..Default::default()
            },
        );
        assert_eq!(select(&c, &wanted).unwrap().len(), 3);
        c.remove("18/pokemons/pm0026_51_00_rare");
        assert!(select(&c, &wanted).is_err());
    }

    #[test]
    fn default_root_is_below_the_model_domain() {
        assert_eq!(
            default_root("https://example.com/abc/", Platform::Android),
            "https://example.com/abc/Android/Adapter.bin"
        );
        assert!(public_base(&default_root(MODEL_API, Platform::Android)).is_ok());
    }

    #[test]
    fn require_public_url_syntax() {
        for s in [
            "http://example.com",
            "https://example.com?a=1",
            "https://name@example.com",
            "",
        ] {
            assert!(public_base(s).is_err());
        }
        assert!(public_base("https://example.com/Models/Android/").is_ok());
    }

    #[test]
    fn unsafe_record_paths_are_rejected_before_access() {
        assert!(
            catalog(
                &Source::Local(Path::new(".")),
                br#"{"_records":[{"projectName":"17","assetBundleName":"projects/../bad"}]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn numeric_project_uses_supplied_platform_directory() {
        use std::io::{BufRead, BufReader, Write};
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cdn = CdnClient::new(&format!(
            "http://{}/test/Android",
            socket.local_addr().unwrap()
        ));
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = socket.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&stream).read_line(&mut request).unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nUnityFS\0",
                )
                .unwrap();
            request
        });
        let record = AbRecord {
            size: 8,
            ..Default::default()
        };
        let data = Source::Remote(cdn)
            .bundle("18/pokemons/pm0026_51_00_rare", &record)
            .unwrap();
        assert_eq!(data, b"UnityFS\0");
        assert!(
            worker
                .join()
                .unwrap()
                .starts_with("GET /test/Android/18/pokemons/pm0026_51_00_rare ")
        );
    }
}
