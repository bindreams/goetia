//! Text of the PowerShell commands a refusal prints for a person to paste.

/// The command that makes Administrators the owner of the folder `path` (UTF-16) and `dacl` (SDDL, `D:P(..)..`) all its
/// permissions, whatever it had. It is one line that means the same typed at a cmd prompt and at a PowerShell one, and
/// needs an elevated token.
///
/// - `takeown` first: an administrator may always take ownership, and an owner may always change the permissions.
/// - The permissions are set by one call, never reset and then narrowed, so nobody gains a right in between.
/// - PowerShell would expand a `$` in the double quotes before the command runs, so what a variable would hold is kept
///   in the application domain. No cmdlet is used: Windows PowerShell started from a cmd that PowerShell 7 started
///   loads PowerShell 7's modules.
///
/// Measured on Windows Server 2025: where a junction has taken the folder's place, or is in the folder, the command
/// changes the junction and leaves what it leads to as it was. A file in the folder that inherits its permissions gets
/// the folder's new ones, a hard link's target too; an ordinary user can only link a file they may already modify.
pub(crate) fn restoring_command(path: &[u16], dacl: &str) -> String {
    let path = shell_quoted(path);
    command(&taking_statements(&path, " /A", dacl))
}

/// The command that renames the folder `path` (UTF-16) to its name, `.old-` and the time, in the folder it is in. It is
/// one line that means the same typed at a cmd prompt and at a PowerShell one, uses no cmdlet for the reason
/// [`restoring_command`] gives, and needs an elevated token. Where the new name is taken, it fails and changes nothing.
pub(crate) fn moving_aside_command(path: &[u16]) -> String {
    command(&moving_statement(&shell_quoted(path)))
}

/// [`moving_aside_command`] for a folder that Administrators may not rename as it is: the command first makes the person
/// who runs it the owner and gives SYSTEM and Administrators full control and nobody else any right.
///
/// The owner is what tells the folder from one goetia made if the move then fails: it is not Administrators, and an
/// account that kept a handle to the folder can change its entries through it, but cannot make Administrators the owner.
pub(crate) fn taking_and_moving_aside_command(path: &[u16]) -> String {
    let path = shell_quoted(path);
    let take = taking_statements(&path, "", "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    command(&format!("{take}; {}", moving_statement(&path)))
}

/// `statements` as a command line that runs them in Windows PowerShell.
fn command(statements: &str) -> String {
    format!("powershell -NoProfile -Command \"{statements}\"")
}

/// The statements that make an account the owner of the folder `path`, a PowerShell expression, and `dacl` (SDDL) all its
/// permissions. `to` is `takeown`'s option for the account: ` /A` is Administrators, and none the person who runs it.
fn taking_statements(path: &str, to: &str, dacl: &str) -> String {
    format!(
        "takeown /F {path}{to}; \
         [AppDomain]::CurrentDomain.SetData('acl', [System.Security.AccessControl.DirectorySecurity]::new()); \
         [AppDomain]::CurrentDomain.GetData('acl').SetSecurityDescriptorSddlForm('{dacl}', 'Access'); \
         [System.IO.Directory]::SetAccessControl({path}, [AppDomain]::CurrentDomain.GetData('acl'))"
    )
}

/// The statement of [`moving_aside_command`] for `path`, a PowerShell expression.
fn moving_statement(path: &str) -> String {
    format!("[System.IO.Directory]::Move({path}, {path} + '.old-' + [DateTime]::Now.ToString('yyyyMMdd-HHmmss'))")
}

/// `path` (UTF-16, which need not be valid) as a PowerShell expression that survives the double quotes of a command
/// line in cmd and in PowerShell: [`powershell_quoted`], with each character either would expand or end the quotes at,
/// and each that is not printable ASCII, given by its number. `path` is absolute, so its first character is neither.
fn shell_quoted(path: &[u16]) -> String {
    let plain = |unit: u16| {
        u8::try_from(unit)
            .ok()
            .filter(|byte| matches!(byte, b' '..=b'~') && !matches!(byte, b'"' | b'$' | b'%' | b'`'))
            .map(char::from)
    };
    debug_assert!(path.first().is_some_and(|&unit| plain(unit).is_some()));
    let mut parts = Vec::new();
    let mut text = String::new();
    for &unit in path {
        match plain(unit) {
            Some(c) => text.push(c),
            None => {
                if !text.is_empty() {
                    parts.push(powershell_quoted(&std::mem::take(&mut text)));
                }
                parts.push(format!("[char]0x{unit:04X}"));
            }
        }
    }
    if !text.is_empty() {
        parts.push(powershell_quoted(&text));
    }
    match &parts[..] {
        [whole] => whole.clone(),
        _ => format!("({})", parts.join(" + ")),
    }
}

/// `path` as a PowerShell string that holds it as it is: in single quotes, in which nothing is expanded, with each
/// character PowerShell reads as a single quote (`'` and the typographic `‘’‚‛`) doubled.
pub(super) fn powershell_quoted(path: &str) -> String {
    let mut quoted = String::from("'");
    for c in path.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

#[cfg(test)]
#[path = "powershell_tests.rs"]
mod powershell_tests;
