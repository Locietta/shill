use std::borrow::Cow;
use std::io::Write as _;

use clap::Parser;

use brush_core::{ExecutionResult, Shell, builtins};

/// Unset a variable.
#[derive(Parser)]
pub(crate) struct UnsetCommand {
    #[clap(flatten)]
    name_interpretation: UnsetNameInterpretation,

    /// Names of variables to unset.
    names: Vec<String>,
}

#[derive(Parser)]
#[clap(group = clap::ArgGroup::new("name-interpretation").multiple(false).required(false))]
pub(crate) struct UnsetNameInterpretation {
    /// Treat each name as a shell function.
    #[arg(short = 'f', group = "name-interpretation")]
    shell_functions: bool,

    /// Treat each name as a shell variable.
    #[arg(short = 'v', group = "name-interpretation")]
    shell_variables: bool,

    /// Treat each name as a name reference.
    #[arg(short = 'n', group = "name-interpretation")]
    name_references: bool,
}

impl UnsetNameInterpretation {
    pub const fn unspecified(&self) -> bool {
        !self.shell_functions && !self.shell_variables && !self.name_references
    }
}

brush_clap_adapter::impl_parse_args!(UnsetCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for UnsetCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        //
        // TODO(nameref): implement nameref
        //
        // sill: `unset -n ref` unsets the nameref itself, not its target; a name that isn't a
        // nameref is left alone, as in bash.
        if self.name_interpretation.name_references {
            let mut result = ExecutionResult::success();
            for name in &self.names {
                let is_nameref = context
                    .shell
                    .env()
                    .get(name.as_str())
                    .is_some_and(|(_, var)| var.is_treated_as_nameref());
                if is_nameref && let Err(e) = context.shell.env_mut().unset_raw(name.as_str()) {
                    writeln!(context.stderr(), "{}: {name}: cannot unset: {e}", context.command_name)?;
                    result = ExecutionResult::general_error();
                }
            }
            return Ok(result);
        }

        let unspecified = self.name_interpretation.unspecified();
        let mut exit_result = ExecutionResult::success();

        #[expect(clippy::needless_continue)]
        for name in &self.names {
            if unspecified || self.name_interpretation.shell_variables {
                // Try to parse the name as a parameter. If we can't, don't bail; it may not be a
                // valid variable name/parameter but could still be a function name.
                if let Ok(parameter) =
                    brush_parser::word::parse_parameter(name, &context.shell.parser_options())
                {
                    // shill: report readonly variable errors and continue to remaining operands.
                    let unset_res = match parameter {
                        brush_parser::word::Parameter::Positional(_) => continue,
                        brush_parser::word::Parameter::Special(_) => continue,
                        brush_parser::word::Parameter::Named(var_name) => context
                            .shell
                            .env_mut()
                            .unset(var_name.as_str())
                            .map(|opt| opt.is_some()),
                        brush_parser::word::Parameter::NamedWithIndex {
                            name: var_name,
                            index,
                        } => unset_array_index(context.shell, var_name.as_str(), index.as_str()),
                        brush_parser::word::Parameter::NamedWithAllIndices {
                            name: _,
                            concatenate: _,
                        } => continue,
                    };

                    match unset_res {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(e)
                            if !context.shell.options().posix_mode
                                && matches!(e.kind(), brush_core::ErrorKind::ReadonlyVariable) =>
                        {
                            writeln!(
                                context.stderr(),
                                "{}: {name}: cannot unset: readonly variable",
                                context.command_name
                            )?;
                            exit_result = ExecutionResult::general_error();
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }

            // TODO(unset): Deal with readonly functions
            if unspecified || self.name_interpretation.shell_functions {
                if context.shell.undefine_func(name) {
                    continue;
                }
            }
        }

        Ok(exit_result)
    }
}

fn unset_array_index(
    shell: &mut Shell<impl brush_core::ShellExtensions>,
    name: &str,
    index: &str,
) -> Result<bool, brush_core::Error> {
    // First check to see if it's an associative array.
    // sill: through namerefs.
    let is_assoc_array = shell
        .env()
        .get_resolved(name)
        .is_some_and(|(_, var)| var.value().is_associative_array());

    // Compute which index we should actually use. For indexed arrays, we need to evaluate
    // the index string as an arithmetic expression first.
    let index_to_use: Cow<'_, str> = if is_assoc_array {
        index.into()
    } else {
        // First evaluate the index expression.
        let index_as_expr = brush_parser::arithmetic::parse(index)?;
        let evaluated_index = shell.eval_arithmetic(&index_as_expr)?;
        evaluated_index.to_string().into()
    };

    // Now we can try to unset, and return the result.
    shell.env_mut().unset_index(name, index_to_use.as_ref())
}
