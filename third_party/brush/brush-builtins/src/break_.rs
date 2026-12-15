use std::io::Write as _;

use brush_core::{
    ExecutionControlFlow, ExecutionExitCode, ExecutionResult,
    builtins::{self, ContentOptions, ContentType, Invocation, ParseArgs, UsageError},
};

/// Breaks out of a control-flow loop.
// shill: custom ParseArgs so loop-depth is checked before option parsing and Bash's
// exact operand/out-of-range/clamping rules match `compound_cmds/for.yaml`.
pub(crate) struct BreakCommand {
    args: Vec<String>,
}

impl ParseArgs for BreakCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [n]\n"),
            ContentType::ShortDescription => {
                format!("{name} - Exit for, while, or until loops.\n")
            }
            ContentType::DetailedHelp | ContentType::ManPage => format!(
                "{name}: {name} [n]\n    Exit for, while, or until loops.\n\n    Exit a FOR, WHILE or UNTIL loop.  If N is specified, break N enclosing\n    loops.\n"
            ),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let args = invocation.into_args().into_iter().map(String::from).collect();
        Ok(Self { args })
    }
}

pub(crate) fn execute_loop_control<SE: brush_core::ShellExtensions>(
    context: &brush_core::ExecutionContext<'_, SE>,
    args: &[String],
    is_break: bool,
) -> Result<ExecutionResult, brush_core::Error> {
    let cmd = &context.command_name;
    let loop_depth = context.shell.loop_depth();

    // Bash checks whether we are inside a loop BEFORE parsing options or operands.
    if loop_depth == 0 {
        writeln!(
            context.stderr(),
            "{cmd}: only meaningful in a `for', `while', or `until' loop"
        )?;
        return Ok(ExecutionResult::success());
    }

    let mut rest = args;
    if let Some(first) = rest.first() {
        if first == "--help" {
            let text = if is_break {
                BreakCommand::content(cmd, ContentType::DetailedHelp, &ContentOptions::default())?
            } else {
                crate::continue_::ContinueCommand::content(
                    cmd,
                    ContentType::DetailedHelp,
                    &ContentOptions::default(),
                )?
            };
            write!(context.stdout(), "{text}")?;
            return Ok(ExecutionExitCode::InvalidUsage.into());
        }
        if first == "--" {
            rest = &rest[1..];
        }
    }

    if rest.len() > 1 {
        writeln!(context.stderr(), "{cmd}: too many arguments")?;
        let mut result = ExecutionResult::general_error();
        if !context.shell.options().interactive {
            result.next_control_flow = ExecutionControlFlow::ExitShell;
        }
        return Ok(result);
    }

    let count: i64 = if let Some(arg) = rest.first() {
        let Ok(n) = arg.trim().parse::<i64>() else {
            writeln!(context.stderr(), "{cmd}: {arg}: numeric argument required")?;
            let mut result: ExecutionResult = ExecutionExitCode::InvalidUsage.into();
            if !context.shell.options().interactive {
                result.next_control_flow = ExecutionControlFlow::ExitShell;
            }
            return Ok(result);
        };
        n
    } else {
        1
    };

    if count <= 0 {
        let arg = rest.first().map_or("0", String::as_str);
        writeln!(context.stderr(), "{cmd}: {arg}: loop count out of range")?;
        let mut result = ExecutionResult::general_error();
        // In bash, a non-positive loop count leaves every enclosing loop in the current scope.
        result.next_control_flow = ExecutionControlFlow::BreakLoop {
            levels: loop_depth - 1,
        };
        return Ok(result);
    }

    let levels = usize::try_from(count)
        .unwrap_or(usize::MAX)
        .min(loop_depth)
        - 1;

    let mut result = ExecutionResult::success();
    result.next_control_flow = if is_break {
        ExecutionControlFlow::BreakLoop { levels }
    } else {
        ExecutionControlFlow::ContinueLoop { levels }
    };
    Ok(result)
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for BreakCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        execute_loop_control(&context, &self.args, true)
    }
}
