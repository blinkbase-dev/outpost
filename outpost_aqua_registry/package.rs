use std::collections::BTreeMap;
use std::path::Path;
use std::{fmt, iter};

use percent_encoding::percent_decode_str;
use regex::Regex;
use url::Url;

use crate::expr::{AquaExpr, AquaExprEnv, AquaExprError};
use crate::registry::{
	_empty_as_none,
	_host,
	AquaChecksum,
	AquaChecksumAlgorithm,
	AquaChecksumFileFormat,
	AquaChecksumPattern,
	AquaChecksumType,
	AquaFile,
	AquaFormatOverride,
	AquaOverride,
	AquaPackage,
	AquaPackageType,
	AquaVar,
	AquaVersionOverride,
	AquaVersionSource,
};
use crate::template::{AquaTemplate, AquaTemplateError, AquaTemplateInput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AquaVersionProvider<'a> {
	GithubReleases {
		owner: &'a str,
		repo: &'a str,
	},
	GithubTags {
		owner: &'a str,
		repo: &'a str,
	},
	ForgeReleases {
		r#type: AquaPackageType,
		host: &'a str,
		owner: &'a str,
		repo: &'a str,
	},
}

#[derive(Debug)]
pub struct AquaAsset {
	pub r#type: AquaPackageType,
	pub repo_owner: Option<String>,
	pub repo_name: Option<String>,
	pub url: Url,
	pub name: String,
	pub format: AquaFormat,
	pub files: Vec<AquaAssetFile>,
	pub checksum: Option<AquaAssetChecksum>,
	pub private: bool,
}

#[derive(Debug)]
pub struct AquaAssetFile {
	pub name: String,
	pub path: String,
	pub link: Option<String>,
	pub hard: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AquaFormat {
	Raw,
	Tar,
	TarGz,
	TarXz,
	TarZst,
	Gz,
	Xz,
	Zst,
	Zip,
}

#[derive(Debug)]
pub struct AquaAssetChecksum {
	pub url: Url,
	pub algorithm: AquaChecksumAlgorithm,
	pub file_format: Option<AquaChecksumFileFormat>,
	pub pattern: Option<AquaChecksumPattern>,
}

impl AquaAssetChecksum {
	// find the checksum of an asset, by the name it is saved as, in the content of the checksum file
	pub fn find(&self, content: &str, asset: &str) -> Result<String, AquaChecksumError> {
		let file_name = asset.rsplit('/').next().unwrap_or(asset);
		let checksum = match self.file_format {
			Some(AquaChecksumFileFormat::Raw) => Some(content.trim()),
			Some(AquaChecksumFileFormat::Regexp) => {
				let pattern = self.pattern.as_ref().ok_or(AquaChecksumError::MissingPattern)?;
				let checksum_regex = Regex::new(&pattern.checksum).map_err(|error| AquaChecksumError::InvalidPattern(error.to_string()))?;
				match _empty_as_none(pattern.file.as_deref()) {
					// without a file pattern, take the checksum from the first matching line and treat an empty capture as no match
					None => {
						let captures = content.lines().filter_map(|line| checksum_regex.captures(line)?.get(1));
						captures.map(|capture| capture.as_str()).find(|checksum| !checksum.is_empty())
					}
					Some(file) => {
						let file_regex = Regex::new(file).map_err(|error| AquaChecksumError::InvalidPattern(error.to_string()))?;
						let checksums: BTreeMap<&str, &str> = content
							.lines()
							.filter_map(|line| {
								let file = file_regex.captures(line)?.get(1)?.as_str();
								let checksum = checksum_regex.captures(line)?.get(1)?.as_str();
								(!file.is_empty() && !checksum.is_empty()).then_some((file, checksum))
							})
							.collect();
						checksums.get(asset).or(checksums.get(file_name)).copied()
					}
				}
			}
			Some(AquaChecksumFileFormat::Unknown) => return Err(AquaChecksumError::UnknownFileFormat),
			// a single line without a space or tab is the checksum itself
			None if !content.trim().contains([' ', '\t', '\n']) => Some(content.trim()),
			// without a file format, each line holds a checksum, then a space or tab, then the file name
			None => {
				let checksums: BTreeMap<&str, &str> = content
					.trim()
					.lines()
					.filter_map(|line| {
						let (checksum, name) = line.split_once([' ', '\t'])?;
						// sha256sum marks a file it read in binary mode with a leading *
						Some((name.trim().strip_prefix('*').unwrap_or(name.trim()), checksum))
					})
					.collect();
				// if no line names the file exactly, use the only line whose path ends in that file name
				let file_name_matches: Vec<_> = checksums.iter().filter(|(name, _)| name.rsplit('/').next() == Some(file_name)).collect();
				let unique_file_name_match = match file_name_matches.as_slice() {
					[(_, checksum)] => Some(*checksum),
					_ => None,
				};
				checksums.get(asset).or(checksums.get(file_name)).or(unique_file_name_match).copied()
			}
		};
		let Some(checksum) = checksum.filter(|checksum| !checksum.is_empty()) else {
			return Err(AquaChecksumError::NotFound(asset.to_owned()));
		};
		let length = match self.algorithm {
			AquaChecksumAlgorithm::Md5 => 32,
			AquaChecksumAlgorithm::Sha1 => 40,
			AquaChecksumAlgorithm::Sha256 => 64,
			AquaChecksumAlgorithm::Sha512 => 128,
			AquaChecksumAlgorithm::Unknown => return Err(AquaChecksumError::UnsupportedAlgorithm),
		};
		match checksum.len() == length && checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
			true => Ok(checksum.to_ascii_lowercase()),
			false => Err(AquaChecksumError::InvalidChecksum(checksum.to_owned())),
		}
	}
}

// a view of a package whose fields can be replaced by its version and platform overrides
#[derive(Clone)]
pub struct AquaPackageView<'a> {
	package: &'a AquaPackage,
	version: Option<&'a str>,
	platform: Option<AquaPlatform<'a>>,
	// the package fields, which the overrides replace
	r#type: AquaPackageType,
	name: Option<&'a str>,
	host: Option<&'a str>,
	repo_owner: Option<&'a str>,
	repo_name: Option<&'a str>,
	asset: Option<&'a str>,
	url: Option<&'a str>,
	path: Option<&'a str>,
	files: Option<&'a [AquaFile]>,
	format: Option<&'a str>,
	append_ext: Option<bool>,
	replacements: BTreeMap<&'a str, &'a str>, // an override merges its replacements in, so the map borrows the strings of both
	vars: Option<&'a [AquaVar]>,
	format_overrides: &'a [AquaFormatOverride], // a version override can replace both lists, so they are kept until the platform overrides apply
	overrides: &'a [AquaOverride],
	supported_envs: Option<&'a [String]>,
	rosetta2: bool,
	windows_arm_emulation: bool,
	version_prefix: Option<&'a str>,
	version_source: Option<AquaVersionSource>,
	go_version_path: Option<&'a str>,
	complete_windows_ext: Option<bool>,
	windows_ext: Option<&'a str>,
	checksum: Option<&'a AquaChecksum>,
	private: bool,
	no_asset: bool,
	error_message: Option<&'a str>,
}

impl<'a> AquaPackageView<'a> {
	pub fn new(package: &'a AquaPackage) -> Self {
		Self {
			package,
			version: None,
			platform: None,
			r#type: package.r#type,
			name: _empty_as_none(package.name.as_deref()),
			host: _empty_as_none(package.host.as_deref()),
			repo_owner: _empty_as_none(package.repo_owner.as_deref()),
			repo_name: _empty_as_none(package.repo_name.as_deref()),
			asset: _empty_as_none(package.asset.as_deref()),
			url: _empty_as_none(package.url.as_deref()),
			path: _empty_as_none(package.path.as_deref()),
			files: package.files.as_deref(),
			format: _empty_as_none(package.format.as_deref()),
			append_ext: package.append_ext,
			replacements: _borrow_replacements(package.replacements.as_ref()),
			vars: package.vars.as_deref(),
			format_overrides: package.format_overrides.as_deref().unwrap_or_default(),
			overrides: package.overrides.as_deref().unwrap_or_default(),
			supported_envs: package.supported_envs.as_deref(),
			rosetta2: package.rosetta2.unwrap_or_default(),
			windows_arm_emulation: package.windows_arm_emulation.unwrap_or_default(),
			version_prefix: _empty_as_none(package.version_prefix.as_deref()),
			version_source: package.version_source,
			go_version_path: _empty_as_none(package.go_version_path.as_deref()),
			complete_windows_ext: package.complete_windows_ext,
			windows_ext: _empty_as_none(package.windows_ext.as_deref()),
			checksum: package.checksum.as_ref(),
			private: package.private.unwrap_or_default(),
			no_asset: package.no_asset.unwrap_or_default(),
			error_message: None,
		}
	}

	// apply the version override that the version falls under, which must happen before the platform override
	pub fn with_version(mut self, version: &'a str) -> Self {
		self.version = Some(version);
		let constraint = _empty_as_none(self.package.version_constraint.as_deref());
		// a version override applies only when the package's own constraint does not match the version
		if constraint.is_some_and(|constraint| !_version_matches(constraint, version, self.version_prefix)) {
			let version_override = self.package.version_overrides.iter().flatten().find(|version_override| {
				let constraint = version_override.version_constraint.as_deref();
				let prefix = version_override.version_prefix.as_deref().map_or(self.version_prefix, _empty_as_none);
				constraint.is_some_and(|constraint| _version_matches(constraint, version, prefix))
			});
			if let Some(version_override) = version_override {
				self._apply_version_override(version_override);
			}
		}
		self
	}

	pub fn with_platform(mut self, platform: &AquaPlatform<'a>) -> Self {
		self.platform = Some(*platform);
		self._apply_platform_override(platform);
		self
	}

	// a field present in the override replaces the current value, but an empty string is ignored unless the field is version_prefix, go_version_path or error_message
	fn _apply_version_override(&mut self, version_override: &'a AquaVersionOverride) {
		if let Some(r#type) = version_override.r#type {
			self._reset_for_type(r#type);
			self.r#type = r#type;
		}
		self.host = _empty_as_none(version_override.host.as_deref()).or(self.host);
		self.repo_owner = _empty_as_none(version_override.repo_owner.as_deref()).or(self.repo_owner);
		self.repo_name = _empty_as_none(version_override.repo_name.as_deref()).or(self.repo_name);
		self.asset = _empty_as_none(version_override.asset.as_deref()).or(self.asset);
		self.url = _empty_as_none(version_override.url.as_deref()).or(self.url);
		self.path = _empty_as_none(version_override.path.as_deref()).or(self.path);
		self.files = version_override.files.as_deref().or(self.files);
		self.format = _empty_as_none(version_override.format.as_deref()).or(self.format);
		self.append_ext = version_override.append_ext.or(self.append_ext);
		if let Some(replacements) = &version_override.replacements {
			self.replacements = _borrow_replacements(Some(replacements));
		}
		self.vars = version_override.vars.as_deref().or(self.vars);
		self.format_overrides = version_override.format_overrides.as_deref().unwrap_or(self.format_overrides);
		self.overrides = version_override.overrides.as_deref().unwrap_or(self.overrides);
		self.supported_envs = version_override.supported_envs.as_deref().or(self.supported_envs);
		self.rosetta2 = version_override.rosetta2.unwrap_or(self.rosetta2);
		self.windows_arm_emulation = version_override.windows_arm_emulation.unwrap_or(self.windows_arm_emulation);
		self.version_prefix = version_override.version_prefix.as_deref().map_or(self.version_prefix, _empty_as_none);
		self.version_source = match version_override.version_source {
			Some(AquaVersionSource::Empty) | None => self.version_source,
			source => source,
		};
		self.go_version_path = version_override.go_version_path.as_deref().map_or(self.go_version_path, _empty_as_none);
		self.complete_windows_ext = version_override.complete_windows_ext.or(self.complete_windows_ext);
		self.windows_ext = _empty_as_none(version_override.windows_ext.as_deref()).or(self.windows_ext);
		self.checksum = version_override.checksum.as_ref().or(self.checksum);
		self.no_asset = version_override.no_asset.unwrap_or(self.no_asset);
		self.error_message = version_override.error_message.as_deref().map_or(self.error_message, _empty_as_none);
	}

	// the format override for the os applies first, then only the first matching override
	fn _apply_platform_override(&mut self, platform: &AquaPlatform<'_>) {
		let os = platform.os.as_str();
		let arch = platform.arch.as_str();
		if let Some(format_override) = self.format_overrides.iter().find(|format_override| format_override.goos == os) {
			self.format = _empty_as_none(format_override.format.as_str());
		}
		// envs only ask for the os and arch, and every variant must match, where libc is the only key aqua knows
		let platform_override = self.overrides.iter().find(|platform_override| {
			let goos_matches = _empty_as_none(platform_override.goos.as_deref()).is_none_or(|goos| goos == os);
			let goarch_matches = _empty_as_none(platform_override.goarch.as_deref()).is_none_or(|goarch| goarch == arch);
			let envs_match = platform_override.envs.as_deref().is_none_or(|envs| _envs_match(envs, platform, false, false));
			let mut variants = platform_override.variants.iter().flatten();
			let variants_match = variants.all(|variant| variant.key == "libc" && platform.variant(&variant.key) == variant.value);
			goos_matches && goarch_matches && envs_match && variants_match
		});
		let Some(platform_override) = platform_override else {
			return;
		};
		if let Some(r#type) = platform_override.r#type {
			self._reset_for_type(r#type);
			self.r#type = r#type;
		}
		self.host = _empty_as_none(platform_override.host.as_deref()).or(self.host);
		self.asset = _empty_as_none(platform_override.asset.as_deref()).or(self.asset);
		self.url = _empty_as_none(platform_override.url.as_deref()).or(self.url);
		self.path = _empty_as_none(platform_override.path.as_deref()).or(self.path);
		self.files = platform_override.files.as_deref().or(self.files);
		self.format = _empty_as_none(platform_override.format.as_deref()).or(self.format);
		self.append_ext = platform_override.append_ext.or(self.append_ext);
		self.replacements.extend(_borrow_replacements(platform_override.replacements.as_ref()));
		self.vars = platform_override.vars.as_deref().or(self.vars);
		self.complete_windows_ext = platform_override.complete_windows_ext.or(self.complete_windows_ext);
		self.windows_ext = _empty_as_none(platform_override.windows_ext.as_deref()).or(self.windows_ext);
		self.checksum = platform_override.checksum.as_ref().or(self.checksum);
	}

	// switching type drops the fields only the old type used, because an override cannot unset them
	fn _reset_for_type(&mut self, r#type: AquaPackageType) {
		if r#type != self.r#type {
			self.host = None;
		}
		match r#type {
			// forge types do not support private, so an override that switches to one drops the flag
			AquaPackageType::ForgejoRelease | AquaPackageType::GiteaRelease | AquaPackageType::GitlabRelease => {
				self.url = None;
				self.path = None;
				self.go_version_path = None;
				self.private = false;
			}
			AquaPackageType::GithubRelease => {
				self.url = None;
				self.path = None;
				self.go_version_path = None;
			}
			AquaPackageType::GithubContent => {
				self.asset = None;
				self.url = None;
				self.go_version_path = None;
			}
			AquaPackageType::GithubArchive => {
				self.asset = None;
				self.url = None;
				self.path = None;
				self.format = None;
				self.go_version_path = None;
			}
			AquaPackageType::Http => {
				self.asset = None;
				self.path = None;
				self.go_version_path = None;
			}
			AquaPackageType::GoInstall | AquaPackageType::GoBuild => {
				self.asset = None;
				self.url = None;
				self.format = None;
				self.append_ext = None;
				self.rosetta2 = false;
				self.windows_arm_emulation = false;
				self.complete_windows_ext = None;
				self.windows_ext = None;
			}
			AquaPackageType::Cargo => {
				self.asset = None;
				self.url = None;
				self.path = None;
				self.format = None;
				self.append_ext = None;
				self.rosetta2 = false;
				self.windows_arm_emulation = false;
				self.go_version_path = None;
				self.complete_windows_ext = None;
				self.windows_ext = None;
			}
			AquaPackageType::Unknown => {}
		}
	}
}

impl<'a> AquaPackageView<'a> {
	// return the provider that lists the package versions, or none for a package without a repository, which needs an exact version
	pub fn version_provider(&self) -> Result<Option<AquaVersionProvider<'a>>, AquaPackageError> {
		match self.r#type {
			AquaPackageType::ForgejoRelease | AquaPackageType::GiteaRelease | AquaPackageType::GitlabRelease => {
				return Ok(Some(AquaVersionProvider::ForgeReleases {
					r#type: self.r#type,
					host: _host(self.r#type, self.host).ok_or(AquaPackageError::MissingField("host"))?,
					owner: self.repo_owner.ok_or(AquaPackageError::MissingField("repo_owner"))?,
					repo: self.repo_name.ok_or(AquaPackageError::MissingField("repo_name"))?,
				}));
			}
			AquaPackageType::GithubArchive | AquaPackageType::GithubContent | AquaPackageType::GithubRelease | AquaPackageType::Http => {}
			r#type => return Err(AquaPackageError::UnsupportedType(r#type)),
		}
		if self.go_version_path.is_some() {
			return Err(AquaPackageError::UnsupportedGoProxy);
		}
		let Some((owner, repo)) = self.repo_owner.zip(self.repo_name) else {
			return Ok(None);
		};
		Ok(Some(match self.version_source {
			Some(AquaVersionSource::GithubTag) => AquaVersionProvider::GithubTags { owner, repo },
			_ => AquaVersionProvider::GithubReleases { owner, repo },
		}))
	}

	// decide whether the package allows a version, leaving prereleases and drafts to the caller
	pub fn accepts_version(&self, version: &str) -> Result<bool, AquaPackageError> {
		let prefix = _empty_as_none(self.package.version_prefix.as_deref());
		let filter = _empty_as_none(self.package.version_filter.as_deref());
		let no_asset = self.package.no_asset.unwrap_or_default();
		if _version_matches_filter(_empty_as_none(self.package.version_constraint.as_deref()), filter, version, prefix)? {
			return Ok(!no_asset);
		}
		// when the package does not match, the first version override that matches gives the answer
		for version_override in self.package.version_overrides.iter().flatten() {
			let prefix = version_override.version_prefix.as_deref().map_or(prefix, _empty_as_none);
			let filter = version_override.version_filter.as_deref().or(filter);
			let constraint = _empty_as_none(version_override.version_constraint.as_deref());
			if _version_matches_filter(constraint, filter, version, prefix)? {
				// an error message means the version cannot be installed, so it counts as no asset
				let no_asset = match version_override.error_message.as_deref() {
					Some(message) => !message.is_empty(),
					None => version_override.no_asset.unwrap_or(no_asset),
				};
				return Ok(!no_asset);
			}
		}
		Ok(false)
	}

	// none when the package does not support the platform
	pub fn asset(&self, vars: &BTreeMap<String, String>) -> Result<Option<AquaAsset>, AquaPackageError> {
		let version = self.version.ok_or(AquaPackageError::MissingField("version"))?;
		let platform = self.platform.ok_or(AquaPackageError::MissingField("platform"))?;
		let is_supported = match self.supported_envs {
			Some(envs) => _envs_match(envs, &platform, self.rosetta2, self.windows_arm_emulation),
			None => true, // a package without supported envs runs everywhere
		};
		if !is_supported {
			return Ok(None);
		}
		let vars = self._vars(vars)?;
		if self.no_asset {
			return Err(AquaPackageError::NoAsset);
		}
		if let Some(message) = self.error_message {
			return Err(AquaPackageError::Message(message.to_owned()));
		}
		self._render(version, &platform, &vars).map(Some)
	}

	// a var keeps the user's value or else the first default it is given, and a required var without either fails
	// the user's vars pass through even when the package does not declare them
	fn _vars(&self, user_vars: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, AquaPackageError> {
		let mut vars = user_vars.clone();
		for var in self.vars.into_iter().flatten() {
			if var.name.is_empty() {
				return Err(AquaPackageError::MissingField("var name"));
			}
			if vars.contains_key(&var.name) {
				continue;
			}
			match &var.default {
				Some(default) => {
					vars.insert(var.name.clone(), default.clone());
				}
				None if var.required.unwrap_or_default() => return Err(AquaPackageError::MissingVar(var.name.clone())),
				None => {}
			}
		}
		Ok(vars)
	}

	fn _render(&self, version: &str, platform: &AquaPlatform<'_>, vars: &BTreeMap<String, String>) -> Result<AquaAsset, AquaPackageError> {
		let semver = self.version_prefix.and_then(|prefix| version.strip_prefix(prefix)).unwrap_or(version);
		// on arm64 a package marked for rosetta2 or windows arm emulation downloads its amd64 build
		let arch = match _emulates_amd64(platform, self.rosetta2, self.windows_arm_emulation) {
			true => "amd64",
			false => platform.arch.as_str(),
		};
		// a github archive is always the tar.gz that github generates for the tag
		let format_name = match self.r#type {
			AquaPackageType::GithubArchive | AquaPackageType::GoBuild => "tar.gz",
			_ => self.format.unwrap_or_default(),
		};
		let input = AquaTemplateInput {
			version: Some(version),
			semver: Some(semver),
			goos: Some(platform.os.as_str()),
			goarch: Some(platform.arch.as_str()),
			os: Some(_replace(&self.replacements, platform.os.as_str())),
			arch: Some(_replace(&self.replacements, arch)),
			format: Some(format_name),
			vars: Some(vars),
			..AquaTemplateInput::default()
		};
		let (url, name, asset) = self._locate_asset(&input, version, platform)?;
		// when the package names no format, the asset name decides it, so foo, foo.exe and foo.jar are raw and foo.tar.gz is tar.gz
		let format = match format_name {
			"" if Path::new(&asset).extension().is_none_or(|ext| ext == "exe" || ext == "jar") => "raw",
			"" => _split_ext(&asset).1.ok_or_else(|| AquaPackageError::UnknownFormat(asset.clone()))?,
			format => format,
		};
		let format = match format {
			"raw" => AquaFormat::Raw,
			"tar" => AquaFormat::Tar,
			"tar.gz" | "tgz" => AquaFormat::TarGz,
			"tar.xz" | "txz" => AquaFormat::TarXz,
			"tar.zst" => AquaFormat::TarZst,
			"gz" => AquaFormat::Gz,
			"xz" => AquaFormat::Xz,
			"zst" => AquaFormat::Zst,
			"zip" => AquaFormat::Zip,
			format => return Err(AquaPackageError::UnsupportedFormat(format.to_owned())),
		};
		let files = self._locate_files(&input, &asset, format, version, platform)?;
		let checksum = self._locate_checksum(&input, &url, &asset, version, platform, arch)?;
		Ok(AquaAsset {
			r#type: self.r#type,
			repo_owner: self.repo_owner.map(str::to_owned),
			repo_name: self.repo_name.map(str::to_owned),
			url,
			name,
			format,
			files,
			checksum,
			private: self.private,
		})
	}

	fn _locate_asset(&self, input: &AquaTemplateInput<'_>, version: &str, platform: &AquaPlatform<'_>) -> Result<(Url, String, String), AquaPackageError> {
		let repo_owner = self.repo_owner.ok_or(AquaPackageError::MissingField("repo_owner"));
		let repo_name = self.repo_name.ok_or(AquaPackageError::MissingField("repo_name"));
		let template = self.asset.ok_or(AquaPackageError::MissingField("asset"));
		let (url, asset) = match self.r#type {
			AquaPackageType::ForgejoRelease | AquaPackageType::GiteaRelease | AquaPackageType::GithubRelease | AquaPackageType::GitlabRelease => {
				let asset = self._append_exts(AquaTemplate::parse(template?)?.render(input)?, version, platform);
				(self._release_url(self.r#type, version, &asset)?, asset)
			}
			AquaPackageType::GithubArchive => {
				let archive = format!("{version}.tar.gz");
				let segments = [repo_owner?, repo_name?, "archive", "refs", "tags"].into_iter().chain(archive.split('/'));
				(_url("github.com", segments)?, String::new())
			}
			AquaPackageType::GithubContent => {
				let template = self.path.ok_or(AquaPackageError::MissingField("path"))?;
				let asset = self._append_exts(AquaTemplate::parse(template)?.render(input)?, version, platform);
				let segments = [repo_owner?, repo_name?].into_iter().chain(version.split('/'));
				(_url("raw.githubusercontent.com", segments.chain(asset.split('/')))?, asset)
			}
			AquaPackageType::Http => {
				let template = self.url.ok_or(AquaPackageError::MissingField("url"))?;
				let url = self._append_exts(AquaTemplate::parse(template)?.render(input)?, version, platform);
				let url = Url::parse(&url).map_err(|_| AquaPackageError::InvalidUrl(url))?;
				let asset = self._append_exts(_url_file_name(&url), version, platform);
				(url, asset)
			}
			r#type => return Err(AquaPackageError::UnsupportedType(r#type)),
		};
		// a github archive has no asset, so it is saved under the last segment of its url
		let name = match asset.is_empty() {
			true => _url_file_name(&url),
			false => asset.rsplit('/').next().unwrap_or(&asset).to_owned(),
		};
		Ok((url, name, asset))
	}

	// find each file in the download, which is the download itself for a plain binary, or its src
	// path or name inside an archive such as gh_2.0.0_linux_amd64/bin/gh
	fn _locate_files(
		&self,
		input: &AquaTemplateInput<'_>,
		asset: &str,
		format: AquaFormat,
		version: &str,
		platform: &AquaPlatform<'_>,
	) -> Result<Vec<AquaAssetFile>, AquaPackageError> {
		// if no files are listed, one file is named after the last segment of the name or the repository
		let name = self.name.map(|name| name.rsplit('/').next().unwrap_or(name));
		let default_name = name.or(self.repo_owner.and(self.repo_name));
		let file_entries: Vec<(&str, Option<&AquaFile>)> = match self.files.filter(|files| !files.is_empty()) {
			Some(files) => files.iter().map(|file| (file.name.as_str(), Some(file))).collect(),
			None => vec![(default_name.ok_or(AquaPackageError::MissingField("name"))?, None)],
		};
		let (asset_without_ext, _) = _split_ext(asset);
		let mut files = Vec::new();
		for (name, file) in file_entries {
			let src = file.and_then(|file| _empty_as_none(file.src.as_deref()));
			let link = file.and_then(|file| _empty_as_none(file.link.as_deref()));
			let hard = file.and_then(|file| file.hard).unwrap_or_default();
			// the file name is used as a link name and the link is created next to the file, so each must
			// be one path segment, and \ and : are rejected on every os because they have special meaning
			// on windows
			for name in iter::once(name).chain(link) {
				if matches!(name, "" | "." | "..") || name.contains(|c: char| matches!(c, '/' | '\\' | ':') || c.is_ascii_control()) {
					return Err(AquaPackageError::InvalidFileName(name.to_owned()));
				}
			}
			let path = match (format, src) {
				(AquaFormat::Raw, _) => asset.rsplit('/').next().unwrap_or(asset).to_owned(), // a github content path such as bin/fzf-tmux is saved as fzf-tmux
				(_, None) => name.to_owned(),
				(_, Some(src)) => {
					let input = AquaTemplateInput {
						file_name: Some(name),
						asset: Some(asset),
						asset_without_ext: Some(asset_without_ext),
						..*input
					};
					AquaTemplate::parse(src)?.render(&input)?
				}
			};
			let path = match platform.os == AquaOs::Windows && !_has_ext(&path, version) {
				true => path + self._windows_ext(),
				false => path,
			};
			// a link sits next to its file, and one without an extension gets .exe on windows
			let link = link.map(|link| {
				let ext = match platform.os == AquaOs::Windows && !link.contains('.') {
					true => ".exe",
					false => "",
				};
				match path.rsplit_once('/') {
					Some((dir, _)) => format!("{dir}/{link}{ext}"),
					None => format!("{link}{ext}"),
				}
			});
			files.push(AquaAssetFile {
				name: name.to_owned(),
				path,
				link,
				hard,
			});
		}
		Ok(files)
	}

	// none when the package publishes no checksum file for the asset
	fn _locate_checksum(
		&self,
		input: &AquaTemplateInput<'_>,
		url: &Url,
		asset: &str,
		version: &str,
		platform: &AquaPlatform<'_>,
		arch: &str,
	) -> Result<Option<AquaAssetChecksum>, AquaPackageError> {
		let Some(checksum) = self.checksum.filter(|checksum| checksum.enabled.unwrap_or(true)) else {
			return Ok(None);
		};
		// the checksum replacements are merged over the package's, but an empty map clears them
		let mut replacements = match checksum.replacements.as_ref().is_some_and(BTreeMap::is_empty) {
			true => BTreeMap::new(),
			false => self.replacements.clone(),
		};
		replacements.extend(_borrow_replacements(checksum.replacements.as_ref()));
		let input = AquaTemplateInput {
			os: Some(_replace(&replacements, platform.os.as_str())),
			arch: Some(_replace(&replacements, arch)),
			..*input
		};
		let release_type = match checksum.r#type {
			Some(AquaChecksumType::ForgejoRelease) => Some(AquaPackageType::ForgejoRelease),
			Some(AquaChecksumType::GiteaRelease) => Some(AquaPackageType::GiteaRelease),
			Some(AquaChecksumType::GithubRelease) => Some(AquaPackageType::GithubRelease),
			Some(AquaChecksumType::GitlabRelease) => Some(AquaPackageType::GitlabRelease),
			Some(AquaChecksumType::Http) => None,
			Some(AquaChecksumType::Unknown) => return Err(AquaChecksumError::UnsupportedType.into()),
			None => return Err(AquaPackageError::MissingField("checksum type")),
		};
		let url = match release_type {
			Some(r#type) => {
				let template = _empty_as_none(checksum.asset.as_deref()).ok_or(AquaPackageError::MissingField("checksum asset"))?;
				let input = AquaTemplateInput { asset: Some(asset), ..input };
				self._release_url(r#type, version, &AquaTemplate::parse(template)?.render(&input)?)?
			}
			// the url sees the asset url of an http package but not the vars
			None => {
				let template = _empty_as_none(checksum.url.as_deref()).ok_or(AquaPackageError::MissingField("checksum url"))?;
				let asset_url = (self.r#type == AquaPackageType::Http).then_some(url.as_str());
				let input = AquaTemplateInput {
					asset_url,
					vars: None,
					..input
				};
				let url = AquaTemplate::parse(template)?.render(&input)?;
				Url::parse(&url).map_err(|_| AquaPackageError::InvalidUrl(url))?
			}
		};
		let algorithm = match checksum.algorithm {
			Some(AquaChecksumAlgorithm::Unknown) => return Err(AquaChecksumError::UnsupportedAlgorithm.into()),
			Some(algorithm) => algorithm,
			None => return Err(AquaPackageError::MissingField("checksum algorithm")),
		};
		match (checksum.file_format, &checksum.pattern) {
			(Some(AquaChecksumFileFormat::Unknown), _) => return Err(AquaChecksumError::UnknownFileFormat.into()),
			(Some(AquaChecksumFileFormat::Regexp), None) => return Err(AquaChecksumError::MissingPattern.into()),
			_ => {}
		}
		Ok(Some(AquaAssetChecksum {
			url,
			algorithm,
			file_format: checksum.file_format,
			pattern: checksum.pattern.clone(),
		}))
	}

	fn _append_exts(&self, asset: String, version: &str, platform: &AquaPlatform<'_>) -> String {
		if asset.is_empty() {
			return asset;
		}
		// an asset that already has an archive extension, or a raw format, is left as it is
		let format = self.format.filter(|&format| self.append_ext.unwrap_or(true) && format != "raw");
		let has_ext = _split_ext(&asset).1.is_some() || format.is_some_and(|format| asset.ends_with(&format!(".{format}")));
		let asset = match format {
			Some(format) if !has_ext => format!("{asset}.{format}"),
			_ => asset,
		};
		if platform.os != AquaOs::Windows || asset.ends_with(".exe") || asset.ends_with(".jar") {
			return asset;
		}
		// an asset without a format is raw when it has no extension, and the dots in its version do not count
		let raw = match self.format {
			Some(format) => format == "raw",
			None => !_has_ext(&asset, version),
		};
		// scripts from a repository get no extension unless the package asks for one
		let script = matches!(self.r#type, AquaPackageType::GithubContent | AquaPackageType::GithubArchive);
		let complete = self.complete_windows_ext.unwrap_or(!script);
		match raw && complete {
			true => asset + self._windows_ext(),
			false => asset,
		}
	}

	// a checksum file can sit on a release while the package downloads from elsewhere, as oracle.com/sqlcl does
	fn _release_url(&self, r#type: AquaPackageType, version: &str, asset: &str) -> Result<Url, AquaPackageError> {
		let repo_owner = self.repo_owner.ok_or(AquaPackageError::MissingField("repo_owner"))?;
		let repo_name = self.repo_name.ok_or(AquaPackageError::MissingField("repo_name"))?;
		let host = _host(r#type, self.host).ok_or(AquaPackageError::MissingField("host"));
		match r#type {
			AquaPackageType::ForgejoRelease | AquaPackageType::GiteaRelease => _url(host?, [repo_owner, repo_name, "releases", "download", version, asset]),
			// a gitlab namespace and asset may hold slashes that are part of the path
			AquaPackageType::GitlabRelease => {
				let segments = repo_owner.split('/').chain([repo_name, "-", "releases", version, "downloads"]);
				_url(host?, segments.chain(asset.split('/')))
			}
			// a github tag and asset may hold slashes that are part of the path
			AquaPackageType::GithubRelease => {
				let segments = [repo_owner, repo_name, "releases", "download"].into_iter().chain(version.split('/'));
				_url("github.com", segments.chain(asset.split('/')))
			}
			r#type => Err(AquaPackageError::UnsupportedType(r#type)),
		}
	}

	fn _windows_ext(&self) -> &'a str {
		let script = matches!(self.r#type, AquaPackageType::GithubContent | AquaPackageType::GithubArchive);
		self.windows_ext.unwrap_or(if script { ".sh" } else { ".exe" })
	}
}

#[derive(Clone, Copy, Debug)]
pub struct AquaPlatform<'a> {
	pub os: AquaOs,
	pub arch: AquaArch,
	pub variants: &'a [(&'a str, &'a str)], // extra key value pairs an override can ask for, such as libc musl
}

impl AquaPlatform<'_> {
	// a key the platform does not have reads as empty
	fn variant(&self, key: &str) -> &str {
		self.variants.iter().find_map(|&(name, value)| (name == key).then_some(value)).unwrap_or("")
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AquaOs {
	Darwin,
	Linux,
	Windows,
}

impl AquaOs {
	fn as_str(self) -> &'static str {
		match self {
			Self::Darwin => "darwin",
			Self::Linux => "linux",
			Self::Windows => "windows",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AquaArch {
	Amd64,
	Arm64,
}

impl AquaArch {
	fn as_str(self) -> &'static str {
		match self {
			Self::Amd64 => "amd64",
			Self::Arm64 => "arm64",
		}
	}
}

// a filter that fails to parse is an error, but one that fails to evaluate counts as false, and no constraint takes every version
fn _version_matches_filter(constraint: Option<&str>, filter: Option<&str>, version: &str, prefix: Option<&str>) -> Result<bool, AquaPackageError> {
	if prefix.is_some_and(|prefix| !version.starts_with(prefix)) {
		return Ok(false);
	}
	if let Some(filter) = filter {
		let env = AquaExprEnv::VersionFilter { version };
		if !AquaExpr::parse(filter, &env)?.evaluate(&env).unwrap_or(false) {
			return Ok(false);
		}
	}
	Ok(constraint.is_none_or(|constraint| _version_matches(constraint, version, prefix)))
}

// when a prefix is set, a version that does not start with it never matches, and a constraint that fails to evaluate counts as false
fn _version_matches(constraint: &str, version: &str, prefix: Option<&str>) -> bool {
	let Some(semver) = prefix.map_or(Some(version), |prefix| version.strip_prefix(prefix)) else {
		return false;
	};
	let env = AquaExprEnv::VersionConstraint { version, semver };
	AquaExpr::parse(constraint, &env).and_then(|expr| expr.evaluate(&env)).unwrap_or(false)
}

fn _borrow_replacements(replacements: Option<&BTreeMap<String, String>>) -> BTreeMap<&str, &str> {
	replacements.into_iter().flatten().map(|(from, to)| (from.as_str(), to.as_str())).collect()
}

// a key without a replacement, or with an empty one, stays as it is
fn _replace<'s>(replacements: &BTreeMap<&str, &'s str>, key: &'s str) -> &'s str {
	replacements.get(key).copied().filter(|value| !value.is_empty()).unwrap_or(key)
}

// an env is all, an os, an arch or os/arch, and on arm64 a package marked for emulation also matches amd64 envs
fn _envs_match(envs: &[String], platform: &AquaPlatform<'_>, rosetta2: bool, windows_arm_emulation: bool) -> bool {
	let (os, arch) = (platform.os.as_str(), platform.arch.as_str());
	let os_arch = format!("{os}/{arch}");
	if envs.iter().any(|env| [os, arch, os_arch.as_str(), "all"].contains(&env.as_str())) {
		return true;
	}
	if !_emulates_amd64(platform, rosetta2, windows_arm_emulation) {
		return false;
	}
	let os_amd64 = format!("{os}/amd64");
	envs.iter().any(|env| env == "amd64" || *env == os_amd64)
}

fn _emulates_amd64(platform: &AquaPlatform<'_>, rosetta2: bool, windows_arm_emulation: bool) -> bool {
	let emulation = match platform.os {
		AquaOs::Darwin => rosetta2,
		AquaOs::Windows => windows_arm_emulation,
		AquaOs::Linux => false,
	};
	platform.arch == AquaArch::Arm64 && emulation
}

// the extensions aqua strips from an asset name, in its order so tar.gz is found before gz
const EXTENSIONS: [&str; 25] = [
	"tar.br", "tar.bz2", "tar.gz", "tar.lz4", "tar.sz", "tar.xz", "tbr", "tbz", "tbz2", "tgz", "tlz4", "tsz", "txz", "tar.zst", "zip", "gz", "bz2", "lz4", "sz",
	"xz", "zst", "dmg", "pkg", "rar", "tar",
];

// the asset name without its archive extension, and the extension if it has one
fn _split_ext(asset: &str) -> (&str, Option<&str>) {
	for ext in EXTENSIONS {
		if let Some(stem) = asset.strip_suffix(ext).and_then(|stem| stem.strip_suffix('.')) {
			return (stem, Some(ext));
		}
	}
	(asset, None)
}

// any extension counts, such as .bat or .cmd and not only an archive one, but the version is ignored so foo-1.2.3 has none
fn _has_ext(path: &str, version: &str) -> bool {
	let version = version.strip_prefix('v').unwrap_or(version);
	Path::new(&path.replace(version, "")).extension().is_some()
}

// each segment is escaped on its own, so a slash inside one is escaped too
fn _url<'s>(host: &str, segments: impl IntoIterator<Item = &'s str>) -> Result<Url, AquaPackageError> {
	let url = format!("https://{host}");
	let mut url = Url::parse(&url).map_err(|_| AquaPackageError::InvalidUrl(url))?;
	url.path_segments_mut().expect("an https url has a path").pop_if_empty().extend(segments);
	Ok(url)
}

// the url path keeps its escapes, so a %20 in the file name is decoded to a space
fn _url_file_name(url: &Url) -> String {
	let name = url.path().rsplit('/').find(|segment| !segment.is_empty()).unwrap_or_default();
	percent_decode_str(name).decode_utf8_lossy().into_owned()
}

#[derive(Debug)]
pub enum AquaPackageError {
	MissingField(&'static str),
	UnsupportedType(AquaPackageType),
	UnsupportedGoProxy,
	Expr(String),
	NoAsset,
	Message(String),
	MissingVar(String),
	UnknownFormat(String),
	UnsupportedFormat(String),
	Template(String),
	InvalidUrl(String),
	InvalidFileName(String),
	Checksum(AquaChecksumError),
}

impl From<AquaExprError> for AquaPackageError {
	fn from(error: AquaExprError) -> Self {
		Self::Expr(error.to_string())
	}
}

impl From<AquaTemplateError> for AquaPackageError {
	fn from(error: AquaTemplateError) -> Self {
		Self::Template(error.to_string())
	}
}

impl From<AquaChecksumError> for AquaPackageError {
	fn from(error: AquaChecksumError) -> Self {
		Self::Checksum(error)
	}
}

impl fmt::Display for AquaPackageError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::MissingField(field) => write!(f, "the package has no {field}"),
			Self::UnsupportedType(package_type) => write!(f, "the package type {package_type} is not supported"),
			Self::UnsupportedGoProxy => write!(f, "listing versions from the go module proxy is not supported"),
			Self::Expr(message) => write!(f, "{message}"),
			Self::NoAsset => write!(f, "the package has no asset for this version"),
			Self::Message(message) => write!(f, "the package cannot be installed at this version:\n{message}"),
			Self::MissingVar(name) => write!(f, "the package needs a value for the var {name}"),
			Self::UnknownFormat(asset) => write!(f, "the format of the asset '{asset}' is unknown"),
			Self::UnsupportedFormat(format) => write!(f, "the format {format} is not supported"),
			Self::Template(message) => write!(f, "{message}"),
			Self::InvalidUrl(url) => write!(f, "the url '{url}' is not valid"),
			Self::InvalidFileName(name) => write!(f, "the file name '{name}' is not a single file name"),
			Self::Checksum(error) => write!(f, "{error}"),
		}
	}
}

impl std::error::Error for AquaPackageError {}

#[derive(Debug)]
pub enum AquaChecksumError {
	MissingPattern,
	InvalidPattern(String),
	UnknownFileFormat,
	NotFound(String),
	UnsupportedAlgorithm,
	InvalidChecksum(String),
	UnsupportedType,
}

impl fmt::Display for AquaChecksumError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::MissingPattern => write!(f, "the checksum has no pattern"),
			Self::InvalidPattern(message) => write!(f, "the checksum pattern is not valid:\n{message}"),
			Self::UnknownFileFormat => write!(f, "the checksum file format is unknown"),
			Self::NotFound(asset) => write!(f, "the checksum file has no checksum for the asset '{asset}'"),
			Self::UnsupportedAlgorithm => write!(f, "the checksum algorithm is not supported"),
			Self::InvalidChecksum(checksum) => write!(f, "the checksum '{checksum}' is not a hex digest of the algorithm's length"),
			Self::UnsupportedType => write!(f, "the checksum type is not supported"),
		}
	}
}

impl std::error::Error for AquaChecksumError {}
