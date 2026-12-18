//! Retain pins for requests outside the project toolset during an install merge.

use super::{Lockfile, LockfileTool};
use crate::args::BackendArg;
use crate::config::Config;
use crate::task::TaskToolValue;
use crate::toolset::install_state::state_short;
use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

/// A request absent from the project toolset, identified by its selector and lock options.
pub(super) type ExtraBinding = (String, BTreeMap<String, String>);

/// `mise lock` also records task tools. A merge after installing a project
/// or task tool sees only the project toolset. Keep existing bindings for
/// tasks declared by this file's writers, without loading or rendering tasks.
pub(super) fn task_tool_bindings(
    config: &Config,
    configs: &[PathBuf],
    lockfile: &Lockfile,
) -> HashMap<String, HashSet<ExtraBinding>> {
    // Match task discovery's template precedence (global to local), but
    // only consult loaded declarations when a writer actually uses extends.
    let templates = LazyCell::new(|| {
        config
            .config_files
            .values()
            .rev()
            .flat_map(|file| file.task_templates())
            .collect::<HashMap<_, _>>()
    });
    let mut bindings = HashMap::<String, HashSet<ExtraBinding>>::new();
    for (name, value) in configs
        .iter()
        .filter_map(|path| config.config_files.get(path))
        .flat_map(|file| file.tasks())
        .flat_map(|task| {
            let inherited = task
                .extends
                .as_ref()
                .and_then(|name| templates.get(name))
                .into_iter()
                .flat_map(|template| &template.tools)
                .filter(|(name, _)| !task.tools.contains_key(*name));
            task.tools.iter().chain(inherited)
        })
    {
        let Ok(ba) = name.parse::<BackendArg>() else {
            continue;
        };
        let specifier = match value {
            TaskToolValue::String(version) => version,
            TaskToolValue::Map(map) => &map.version,
        };
        let short = state_short(&ba.short);
        // Options can differ by platform. Retain each recorded variant of
        // this selector without applying its metadata to another variant.
        for entry in lockfile.tools_for(&short).into_iter().flatten() {
            if entry.specifiers.contains(specifier) {
                bindings
                    .entry(short.to_string())
                    .or_default()
                    .insert((specifier.clone(), entry.options.clone()));
            }
        }
    }
    bindings
}

/// Task tools and the Python a pipx tool selects can have their own pins.
/// Keep entries bound to their requests unless the merge locked the same
/// selector with the same options itself.
pub(super) fn preserve_extra_bindings(
    merged_tools: &mut Vec<LockfileTool>,
    existing_tools: Option<&Vec<LockfileTool>>,
    selected: &HashSet<ExtraBinding>,
) {
    let Some(existing_tools) = existing_tools else {
        return;
    };
    let binds = |tool: &LockfileTool, (specifier, options): &ExtraBinding| {
        tool.options == *options && tool.specifiers.contains(specifier)
    };
    let unlocked: Vec<&ExtraBinding> = selected
        .iter()
        .filter(|request| !merged_tools.iter().any(|tool| binds(tool, request)))
        .collect();
    for existing_tool in existing_tools {
        let bound: Vec<&ExtraBinding> = unlocked
            .iter()
            .copied()
            .filter(|request| binds(existing_tool, request))
            .collect();
        if !bound.is_empty()
            && !merged_tools.iter().any(|tool| {
                tool.version == existing_tool.version && tool.options == existing_tool.options
            })
        {
            // A shared entry may carry requests that moved to another version.
            let mut tool = existing_tool.clone();
            tool.specifiers
                .retain(|specifier| bound.iter().any(|(selected, _)| selected == specifier));
            merged_tools.push(tool);
        }
    }
}
