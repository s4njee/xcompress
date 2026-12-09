//! GNU update gathers the operand list before scanning the archive. An
//! archived directory turns a request to update that directory into
//! requests for its current children, in directory sort order.
use super::{Action, Operand, Options, Pattern, names, source_diagnostic, transform};
use anyhow::Result;
use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::Component;
use xc_core::entry::{DirectoryOrder, atime};
use xc_core::tarball::IndexedMember;

struct Candidate {
    operand: Operand,
    pattern: Pattern,
    wildcard: bool,
    active: bool,
    found: bool,
}

impl Candidate {
    fn new(operand: Operand) -> Result<Self> {
        let pattern = Pattern::operand(
            &operand.name,
            operand.matching.resolve(false, operand.recursive),
        )?;
        let wildcard = wildcard(&operand);
        Ok(Self {
            active: !operand.name.as_os_str().is_empty(),
            operand,
            pattern,
            wildcard,
            found: false,
        })
    }
}

fn wildcard(operand: &Operand) -> bool {
    if operand.matching.wildcards != Some(true) {
        return false;
    }
    names::member_bytes(&operand.name)
        .iter()
        .any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
}

pub(super) struct Plan<'a> {
    pub operands: Cow<'a, [Operand]>,
    pub read_failed: bool,
    missing: Vec<Operand>,
}

impl Plan<'_> {
    pub(super) fn report_missing(&self, options: &Options) -> Result<bool> {
        let mut err = io::stderr().lock();
        for operand in &self.missing {
            options.report_missing_operand(&mut err, operand, 0, 1)?;
        }
        Ok(!self.missing.is_empty())
    }
}

pub(super) fn plan<'a>(
    options: &'a Options,
    action: Action,
    members: &[IndexedMember],
) -> Result<Plan<'a>> {
    if action != Action::Update {
        let writable =
            |operand: &Operand| !operand.name.as_os_str().is_empty() && !wildcard(operand);
        let operands = if options.members.iter().all(writable) {
            Cow::Borrowed(options.members.as_slice())
        } else {
            Cow::Owned(
                options
                    .members
                    .iter()
                    .filter(|operand| writable(operand))
                    .cloned()
                    .collect(),
            )
        };
        return Ok(Plan {
            operands,
            read_failed: false,
            missing: options
                .members
                .iter()
                .filter(|operand| wildcard(operand))
                .cloned()
                .collect(),
        });
    }

    let mut pending = options
        .members
        .iter()
        .cloned()
        .map(Candidate::new)
        .collect::<Result<Vec<_>>>()?;
    let mut decoder = transform::Decoder::default();
    let mut read_failed = false;
    let mut err = io::stderr().lock();
    for member in members
        .iter()
        .filter(|member| !member.global && member.label.is_none())
    {
        xc_core::check_interrupt()?;
        let path = decoder.indexed_name(&member.name, options, &mut err)?;
        if path.as_os_str().is_empty()
            || options.absolute_names.is_none()
                && path
                    .components()
                    .any(|component| matches!(component, Component::RootDir | Component::ParentDir))
        {
            continue;
        }
        let Some(index) = pending
            .iter()
            .position(|name| name.active && name.pattern.matches_path(&path))
        else {
            continue;
        };
        let matched = &pending[index];
        let disk = matched.operand.directory.join(&path);
        let metadata = if options.follow_symlinks {
            fs::metadata(&disk)
        } else {
            fs::symlink_metadata(&disk)
        };
        let Ok(metadata) = metadata else {
            // Let the normal source walk diagnose missing explicit operands.
            continue;
        };
        let derived = |path| {
            Candidate::new(Operand {
                name: path,
                directory: matched.operand.directory.clone(),
                recursive: options.recursive,
                matching: options.matching,
                exclusions: options.exclusion_scope(),
            })
        };
        let additions = if metadata.is_dir() {
            let mut names =
                match atime::directory(&disk, options.metadata.atime.mode, options.follow_symlinks)
                {
                    Ok(names) => names,
                    Err(error) => {
                        let diagnostic = anyhow::Error::new(error)
                            .context(format!("{}: Cannot open", path.display()));
                        source_diagnostic(&diagnostic, options);
                        read_failed = true;
                        continue;
                    }
                };
            match options.order {
                DirectoryOrder::Native => {}
                DirectoryOrder::Name => names.sort_by(|a, b| a.0.cmp(&b.0)),
                DirectoryOrder::Inode => names.sort_by_key(|entry| entry.1),
            }
            names
                .into_iter()
                .map(|(name, _)| derived(path.join(name)))
                .collect::<Result<Vec<_>>>()?
        } else if xc_core::times::modified(&metadata) > member.update_cutoff {
            if matched.wildcard {
                let name = derived(path)?;
                pending.push(name);
            }
            continue;
        } else {
            Vec::new()
        };
        pending.extend(additions);
        // A pattern stays available to select later headers. Remove its
        // matching literal operand, if any, instead of removing the pattern.
        let remove = if pending[index].wildcard {
            pending[index].found = true;
            pending
                .iter()
                .position(|name| name.active && !name.wildcard && name.pattern.matches_path(&path))
        } else {
            Some(index)
        };
        if let Some(remove) = remove {
            pending[remove].active = false;
        }
    }
    let mut operands = Vec::new();
    let mut missing = Vec::new();
    for name in pending.into_iter().filter(|name| name.active) {
        if !name.wildcard {
            operands.push(name.operand);
        } else if !name.found {
            missing.push(name.operand);
        }
    }
    Ok(Plan {
        operands: Cow::Owned(operands),
        read_failed,
        missing,
    })
}
