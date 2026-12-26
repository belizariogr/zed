mod format_command;
mod parse_command;
mod project_command;
mod query_command;
mod workspace_command;

use anyhow::{Result, bail};

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    match arguments.next().as_deref() {
        None => pascal_language_server::run_stdio(),
        Some("format") => format_command::run(arguments),
        Some("parse") => parse_command::run(arguments),
        Some("project") => project_command::run(arguments),
        Some("query") => query_command::run(arguments),
        Some("workspace") => workspace_command::run(arguments),
        Some(_) => bail!(
            "usage: pascal-language-server\n\n\
             Without arguments, the language server talks over standard input and output.\n\n{}\n\n{}\n\n{}\n\n{}\n\n{}",
            format_command::USAGE,
            parse_command::USAGE,
            project_command::USAGE,
            query_command::USAGE,
            workspace_command::USAGE
        ),
    }
}
