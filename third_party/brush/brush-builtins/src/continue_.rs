use brush_core::builtins::{self, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};

/// Continue to the next iteration of a control-flow loop.
// shill: shares bash-accurate loop-control parsing & clamping with `break_`.
pub(crate) struct ContinueCommand {
    args: Vec<String>,
}

impl ParseArgs for ContinueCommand {
    fn content(
        name: &str,
        content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, brush_core::Error> {
        Ok(match content_type {
            ContentType::ShortUsage => format!("{name}: {name} [n]\n"),
            ContentType::ShortDescription => {
                format!("{name} - Resume for, while, or until loops.\n")
            }
            ContentType::DetailedHelp | ContentType::ManPage => format!(
                "{name}: {name} [n]\n    Resume for, while, or until loops.\n\n    Resumes the next iteration of the enclosing FOR, WHILE or UNTIL loop.\n"
            ),
        })
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        let args = invocation.into_args().into_iter().map(String::from).collect();
        Ok(Self { args })
    }
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for ContinueCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        crate::break_::execute_loop_control(&context, &self.args, false)
    }
}
