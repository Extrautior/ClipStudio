//! `release-tool` — publish-time tooling for the signed update manifest.
//!
//! The private signing key is read only from the `UPDATE_SIGNING_KEY`
//! environment variable and is never printed.

mod manifest;
mod sign;
mod util;

#[cfg(test)]
mod tests;

use std::fs;
use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;

use crate::manifest::AssetSpec;

const USAGE: &str = "release-tool — sign and assemble update manifests

USAGE:
  release-tool keygen --private-out FILE --public-out FILE
  release-tool manifest --app ID --repo OWNER/NAME --version X.Y.Z \\
                        --asset KIND=PATH [--asset KIND=PATH ...] --out FILE
  release-tool sign --manifest FILE --out SIGNATURE
  release-tool verify --manifest FILE --sig FILE --public-key BASE64
  release-tool pubkey
  release-tool sha256sums --out FILE FILE...

sign and pubkey read the private seed from UPDATE_SIGNING_KEY
(base64, 32 bytes). The key is never printed.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(message) = run(&args) {
        eprintln!("release-tool: {message}");
        std::process::exit(1);
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first() else {
        return Err(USAGE.to_owned());
    };
    let rest = &args[1..];
    match command.as_str() {
        "keygen" => cmd_keygen(rest),
        "manifest" => cmd_manifest(rest),
        "sign" => cmd_sign(rest),
        "verify" => cmd_verify(rest),
        "pubkey" => cmd_pubkey(rest),
        "sha256sums" => cmd_sha256sums(rest),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    }
}

type Options = Vec<(String, String)>;

fn parse(args: &[String]) -> Result<(Options, Vec<String>), String> {
    let mut options = Vec::new();
    let mut positionals = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if let Some(name) = argument.strip_prefix("--") {
            if name.is_empty() {
                return Err("empty option name".to_owned());
            }
            index += 1;
            let value = args
                .get(index)
                .ok_or_else(|| format!("missing value for --{name}"))?;
            options.push((name.to_owned(), value.clone()));
        } else {
            positionals.push(argument.clone());
        }
        index += 1;
    }
    Ok((options, positionals))
}

fn one<'a>(options: &'a Options, name: &str) -> Result<&'a str, String> {
    let mut values = options
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.as_str());
    let first = values.next().ok_or_else(|| format!("missing --{name}"))?;
    if values.next().is_some() {
        return Err(format!("--{name} may only be given once"));
    }
    Ok(first)
}

fn all<'a>(options: &'a Options, name: &str) -> Vec<&'a str> {
    options
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .collect()
}

fn check_known(options: &Options, allowed: &[&str]) -> Result<(), String> {
    for (name, _) in options {
        if !allowed.contains(&name.as_str()) {
            return Err(format!("unknown option --{name}"));
        }
    }
    Ok(())
}

fn no_positionals(positionals: &[String]) -> Result<(), String> {
    match positionals.first() {
        Some(value) => Err(format!("unexpected argument {value:?}")),
        None => Ok(()),
    }
}

fn cmd_keygen(args: &[String]) -> Result<(), String> {
    let (options, positionals) = parse(args)?;
    check_known(&options, &["private-out", "public-out"])?;
    no_positionals(&positionals)?;
    let private = PathBuf::from(one(&options, "private-out")?);
    let public = PathBuf::from(one(&options, "public-out")?);
    generate_keypair_files(&private, &public)
}

fn generate_keypair_files(private_path: &Path, public_path: &Path) -> Result<(), String> {
    if private_path == public_path {
        return Err("--private-out and --public-out must differ".to_owned());
    }
    let (_key, seed, public) = sign::generate();
    util::write_new(
        private_path,
        format!("{}\n", util::encode_b64(&seed)).as_bytes(),
    )?;
    if let Err(error) = util::write_new(public_path, format!("{public}\n").as_bytes()) {
        let _ = fs::remove_file(private_path);
        return Err(error);
    }
    Ok(())
}

fn cmd_manifest(args: &[String]) -> Result<(), String> {
    let (options, positionals) = parse(args)?;
    check_known(&options, &["app", "repo", "version", "asset", "out"])?;
    no_positionals(&positionals)?;

    let app = one(&options, "app")?;
    let repository = one(&options, "repo")?;
    let version = one(&options, "version")?;
    let out = PathBuf::from(one(&options, "out")?);

    let asset_texts = all(&options, "asset");
    if asset_texts.is_empty() {
        return Err("at least one --asset KIND=PATH is required".to_owned());
    }
    let mut assets = Vec::with_capacity(asset_texts.len());
    for text in asset_texts {
        assets.push(AssetSpec::parse(text)?);
    }

    let published = util::now_rfc3339();
    let document = manifest::build(app, repository, version, &assets, &published)?;
    util::write_replace(&out, &document.to_json_bytes()?)
}

fn cmd_sign(args: &[String]) -> Result<(), String> {
    let (options, positionals) = parse(args)?;
    check_known(&options, &["manifest", "out"])?;
    no_positionals(&positionals)?;
    let manifest_path = PathBuf::from(one(&options, "manifest")?);
    let signature_path = PathBuf::from(one(&options, "out")?);
    let key = sign::load_env_key()?;
    sign_manifest_file(&manifest_path, &signature_path, &key)
}

fn sign_manifest_file(
    manifest_path: &Path,
    signature_path: &Path,
    key: &SigningKey,
) -> Result<(), String> {
    let bytes = util::read_file(manifest_path)?;
    let signature = sign::sign_b64(key, &bytes);
    util::write_replace(signature_path, format!("{signature}\n").as_bytes())
}

fn cmd_verify(args: &[String]) -> Result<(), String> {
    let (options, positionals) = parse(args)?;
    check_known(&options, &["manifest", "sig", "public-key"])?;
    no_positionals(&positionals)?;
    let manifest_path = PathBuf::from(one(&options, "manifest")?);
    let signature_path = PathBuf::from(one(&options, "sig")?);
    let public_key = one(&options, "public-key")?;

    let bytes = util::read_file(&manifest_path)?;
    let signature = String::from_utf8(util::read_file(&signature_path)?)
        .map_err(|_| "signature file is not UTF-8".to_owned())?;
    sign::verify_b64(public_key, &bytes, signature.trim())?;
    println!("signature valid");
    Ok(())
}

fn cmd_pubkey(args: &[String]) -> Result<(), String> {
    let (options, positionals) = parse(args)?;
    check_known(&options, &[])?;
    no_positionals(&positionals)?;
    let key = sign::load_env_key()?;
    println!("{}", sign::public_b64(&key));
    Ok(())
}

fn cmd_sha256sums(args: &[String]) -> Result<(), String> {
    let (options, positionals) = parse(args)?;
    check_known(&options, &["out"])?;
    let out = PathBuf::from(one(&options, "out")?);
    let text = sha256sums_text(&positionals)?;
    util::write_replace(&out, text.as_bytes())
}

fn sha256sums_text(files: &[String]) -> Result<String, String> {
    if files.is_empty() {
        return Err("at least one file is required".to_owned());
    }
    let mut text = String::new();
    for file in files {
        let path = Path::new(file);
        let hash = util::sha256_file_hex(path)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("invalid file name {}", path.display()))?;
        text.push_str(&format!("{hash}  {name}\n"));
    }
    Ok(text)
}
