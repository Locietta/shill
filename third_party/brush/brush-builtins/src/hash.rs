use clap::Parser;
use std::{io::Write, path::PathBuf};

use brush_core::{ExecutionResult, builtins};

#[derive(Parser)]
pub(crate) struct HashCommand {
    /// Remove entries associated with the given names.
    #[arg(short = 'd')]
    remove: bool,

    /// Display paths in a format usable for input.
    #[arg(short = 'l')]
    display_as_usable_input: bool,

    /// The path to associate with the names.
    #[arg(short = 'p', value_name = "PATH")]
    path_to_use: Option<PathBuf>,

    /// Remove all entries.
    #[arg(short = 'r')]
    remove_all: bool,

    /// Display the paths associated with the names.
    #[arg(short = 't')]
    display_paths: bool,

    /// Names to process.
    names: Vec<String>,
}

brush_clap_adapter::impl_parse_args!(HashCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for HashCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        let mut result = ExecutionResult::success();
        let cmd = &context.command_name;

        if self.remove_all {
            context.shell.program_location_cache_mut().reset();
        } else if self.remove {
            for name in &self.names {
                if !context.shell.program_location_cache_mut().unset(name) {
                    writeln!(context.stderr(), "{cmd}: {name}: not found")?;
                    result = ExecutionResult::general_error();
                }
            }
        } else if self.display_paths {
            for name in &self.names {
                if let Some(path) = context.shell.program_location_cache().get(name) {
                    if self.display_as_usable_input {
                        // shill: bash prints `hash -t -l` unquoted (unlike whole-table `hash -l`).
                        writeln!(
                            context.stdout(),
                            "builtin hash -p {} {name}",
                            brush_core::sys::fs::display_path(&path)
                        )?;
                    } else {
                        let mut prefix = String::new();

                        if self.names.len() > 1 {
                            prefix.push_str(name.as_str());
                            prefix.push('\t');
                        }

                        writeln!(
                            context.stdout(),
                            "{prefix}{}",
                            brush_core::sys::fs::display_path(&path)
                        )?;
                    }
                } else {
                    writeln!(context.stderr(), "{cmd}: {name}: not found")?;
                    result = ExecutionResult::general_error();
                }
            }
        } else if let Some(path) = &self.path_to_use {
            // The shell's working directory is its own state, not the process's, so a
            // relative path is resolved against it before it's inspected -- but reported as given.
            let is_dir = context.shell.absolute_path(path).is_dir();

            for name in &self.names {
                if is_dir {
                    writeln!(
                        context.stderr(),
                        "{cmd}: {}: Is a directory",
                        path.display()
                    )?;
                    result = ExecutionResult::general_error();
                    continue;
                }

                context
                    .shell
                    .program_location_cache_mut()
                    .set(name, path.clone());
            }
        } else if self.names.is_empty() {
            // shill: `hash` / `hash -l` with no names displays the whole table.
            let cache = context.shell.program_location_cache();
            if cache.is_empty() {
                if !self.display_as_usable_input {
                    writeln!(context.stdout(), "{cmd}: hash table empty")?;
                }
            } else if self.display_as_usable_input {
                for (name, path, _) in cache.iter() {
                    let disp = brush_core::sys::fs::display_path(path);
                    let quoted = brush_core::escape::quote_if_needed(
                        &disp,
                        brush_core::escape::QuoteMode::SingleQuote,
                    );
                    writeln!(context.stdout(), "builtin hash -p {quoted} {name}")?;
                }
            } else {
                writeln!(context.stdout(), "hits\tcommand")?;
                for (_, path, hits) in cache.iter() {
                    writeln!(
                        context.stdout(),
                        "{hits:>4}\t{}",
                        brush_core::sys::fs::display_path(path)
                    )?;
                }
            }
        } else {
            for name in &self.names {
                // Remove from the cache if already hashed.
                let _ = context.shell.program_location_cache_mut().unset(name);

                // Names with slashes are accepted silently
                if name.contains('/') {
                    continue;
                }

                // shill: hashing an active shell function or enabled builtin succeeds silently
                // without inserting an external path into the hash table (matching bash).
                if context.shell.funcs().get(name).is_some()
                    || context
                        .shell
                        .builtins()
                        .get(name)
                        .is_some_and(|b| b.is_enabled())
                {
                    continue;
                }

                // Hash the path
                if context
                    .shell
                    .find_first_executable_in_path_using_cache(name)
                    .is_none()
                {
                    writeln!(context.stderr(), "{cmd}: {name}: not found")?;
                    result = ExecutionResult::general_error();
                }
            }
        }

        Ok(result)
    }
}
