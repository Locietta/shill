use clap::Parser;
use itertools::Itertools;
use std::io::Write;

use brush_core::{
    ExecutionExitCode, ExecutionResult, builtins,
    env::{self, EnvironmentLookup, EnvironmentScope},
    error,
    parser::ast,
    variables,
};

/// Add or update exported shell variables.
#[derive(Parser)]
pub(crate) struct ExportCommand {
    /// Names are treated as function names.
    #[arg(short = 'f')]
    names_are_functions: bool,

    /// Un-export the names.
    #[arg(short = 'n')]
    unexport: bool,

    /// Display all exported names.
    #[arg(short = 'p')]
    display_exported_names: bool,

    //
    // Declarations
    //
    // N.B. These are skipped by clap, but filled in by `impl_parse_args!`.
    #[clap(skip)]
    declarations: Vec<brush_core::CommandArg>,
}

brush_clap_adapter::impl_parse_args!(ExportCommand, declarations = declarations);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ExportCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        if self.declarations.is_empty() {
            display_all_exported_vars(&context)?;
            return Ok(ExecutionResult::success());
        }

        let mut result = ExecutionResult::success();
        for decl in &self.declarations {
            let current_result = self.process_decl(&mut context, decl)?;
            if !current_result.is_success() {
                result = current_result;
            }
        }

        Ok(result)
    }
}

impl ExportCommand {
    fn assign_and_export(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        name: &str,
        value: variables::ShellValueLiteral,
        append: bool,
    ) -> Result<ExecutionResult, brush_core::Error> {
        // `export name+=value` appends to the existing value, exactly like a
        // bare `name+=value`. update_or_add always replaces, so when the
        // variable already exists honor the append here. A missing variable
        // falls through: appending to nothing is a plain assignment.
        let res = if append
            && let Some((_, variable)) = context.shell.env_mut().get_mut(name)
        {
            variable.assign(value, true).map(|()| {
                if self.unexport {
                    variable.unexport();
                } else {
                    variable.export();
                }
            })
        } else {
            context.shell.env_mut().update_or_add(
                name,
                value,
                |var| {
                    if self.unexport {
                        var.unexport();
                    } else {
                        var.export();
                    }
                    Ok(())
                },
                EnvironmentLookup::Anywhere,
                EnvironmentScope::Global,
            )
        };

        // shill: outside POSIX mode, report readonly variable errors and keep processing
        // remaining operands; in POSIX mode, propagate so special-builtin fatality applies.
        match res {
            Ok(()) => Ok(ExecutionResult::success()),
            Err(e)
                if !context.shell.options().posix_mode
                    && matches!(e.kind(), error::ErrorKind::ReadonlyVariable) =>
            {
                writeln!(context.stderr(), "{}: {name}: readonly variable", context.command_name)?;
                Ok(ExecutionExitCode::GeneralError.into())
            }
            Err(e) => Err(e),
        }
    }

    fn process_decl(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
        decl: &brush_core::CommandArg,
    ) -> Result<ExecutionResult, brush_core::Error> {
        match decl {
            brush_core::CommandArg::String(s) => {
                // See if this is supposed to be a function name.
                if self.names_are_functions {
                    // Try to find the function already present; if we find it, then mark it
                    // exported.
                    if let Some(func) = context.shell.func_mut(s) {
                        if self.unexport {
                            func.unexport();
                        } else {
                            func.export();
                        }
                    } else {
                        // shill: bash attributes missing function to `export` and exits 1.
                        writeln!(
                            context.stderr(),
                            "{}: {s}: not a function",
                            context.command_name
                        )?;
                        return Ok(ExecutionExitCode::GeneralError.into());
                    }
                } else if let Some((lhs, rhs)) = s.split_once('=') {
                    // shill: dynamic assignments (`export "$assignment"`, `command export k=v`)
                    // arrive as strings and must assign without re-expanding `rhs`.
                    let (name, append) = lhs.strip_suffix('+').map_or((lhs, false), |n| (n, true));
                    if !env::valid_variable_name(name) {
                        writeln!(
                            context.stderr(),
                            "{}: `{s}': not a valid identifier",
                            context.command_name
                        )?;
                        return Ok(ExecutionExitCode::GeneralError.into());
                    }
                    let value = variables::ShellValueLiteral::Scalar(rhs.to_owned());
                    return self.assign_and_export(context, name, value, append);
                } else {
                    // shill: reject non-identifier operands (including dash-prefixed operands
                    // after the first name, e.g. `export v -x`).
                    if !env::valid_variable_name(s) {
                        writeln!(
                            context.stderr(),
                            "{}: `{s}': not a valid identifier",
                            context.command_name
                        )?;
                        return Ok(ExecutionExitCode::GeneralError.into());
                    }
                    // Try to find the variable already present; if we find it, then mark it
                    // exported.
                    // sill: a nameref exports (or unexports) the variable it refers to.
                    if let Some((_, variable)) = {
                        let target = match context.shell.env().resolve_nameref(s)? {
                            brush_core::env::NamerefTarget::Variable(t) => t,
                            brush_core::env::NamerefTarget::Element { .. } => s.clone(),
                        };
                        context.shell.env_mut().get_mut(target)
                    } {
                        if self.unexport {
                            variable.unexport();
                        } else {
                            variable.export();
                        }
                    }
                }
            }
            brush_core::CommandArg::Assignment(assignment) => {
                let name = match &assignment.name {
                    ast::AssignmentName::VariableName(name) => name,
                    ast::AssignmentName::ArrayElementName(_, _) => {
                        // shill: bash rejects array element targets with exit status 1.
                        writeln!(
                            context.stderr(),
                            "{}: `{assignment}': not a valid identifier",
                            context.command_name
                        )?;
                        return Ok(ExecutionExitCode::GeneralError.into());
                    }
                };

                let value = match &assignment.value {
                    ast::AssignmentValue::Scalar(s) => {
                        variables::ShellValueLiteral::Scalar(s.flatten())
                    }
                    ast::AssignmentValue::Array(a) => {
                        // shill: evaluate arithmetic keys on indexed arrays (`export arr=([2+2]=v)`).
                        let is_assoc = context
                            .shell
                            .env()
                            .get_resolved(name)
                            .is_some_and(|(_, v)| v.value().is_associative_array());
                        let mut elems = Vec::with_capacity(a.len());
                        for (k, v) in a {
                            let key = match k {
                                Some(kw) => {
                                    let raw = kw.flatten();
                                    if is_assoc {
                                        Some(raw)
                                    } else {
                                        let parsed = brush_parser::arithmetic::parse(&raw)?;
                                        let n = context.shell.eval_arithmetic(&parsed)?;
                                        Some(n.to_string())
                                    }
                                }
                                None => None,
                            };
                            elems.push((key, v.flatten()));
                        }
                        variables::ShellValueLiteral::Array(variables::ArrayLiteral::new(elems))
                    }
                };

                return self.assign_and_export(context, name, value, assignment.append);
            }
        }

        Ok(ExecutionResult::success())
    }
}

fn display_all_exported_vars(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
) -> Result<(), brush_core::Error> {
    // Enumerate variables, sorted by key.
    for (name, variable) in context.shell.env().iter().sorted_by_key(|v| v.0) {
        if variable.is_exported() {
            let value = variable.value().try_get_cow_str(context.shell);
            if let Some(value) = value {
                writeln!(context.stdout(), "declare -x {name}=\"{value}\"")?;
            } else {
                writeln!(context.stdout(), "declare -x {name}")?;
            }
        }
    }

    Ok(())
}
