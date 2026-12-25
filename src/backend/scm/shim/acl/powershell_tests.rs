use super::*;

fn command(path: &str) -> String {
    let path: Vec<u16> = path.encode_utf16().collect();
    restoring_command(&path, "D:P(A;OICI;FA;;;SY)")
}

#[skuld::test]
fn the_command_takes_ownership_then_sets_the_permissions_at_once() {
    assert_eq!(
        command(r"C:\ProgramData\Goetia"),
        "powershell -NoProfile -Command \"takeown /F 'C:\\ProgramData\\Goetia' /A; \
         [AppDomain]::CurrentDomain.SetData('acl', [System.Security.AccessControl.DirectorySecurity]::new()); \
         [AppDomain]::CurrentDomain.GetData('acl').SetSecurityDescriptorSddlForm('D:P(A;OICI;FA;;;SY)', 'Access'); \
         [System.IO.Directory]::SetAccessControl('C:\\ProgramData\\Goetia', \
         [AppDomain]::CurrentDomain.GetData('acl'))\""
    );
}

/// What cmd or PowerShell would expand in, or end, the double quotes around the command is written as a number, and so
/// is a character a console may not take: the command has none of them, whatever the path.
#[skuld::test]
fn a_character_a_shell_would_change_is_given_by_number() {
    for (path, written) in [
        (r"C:\a b\it's", r"'C:\a b\it''s'"),
        (r"C:\%TEMP%", r"('C:\' + [char]0x0025 + 'TEMP' + [char]0x0025)"),
        ("C:\\$x`n", r"('C:\' + [char]0x0024 + 'x' + [char]0x0060 + 'n')"),
        ("C:\\é\u{201c}", r"('C:\' + [char]0x00E9 + [char]0x201C)"),
        ("C:\\\u{1F600}", r"('C:\' + [char]0xD83D + [char]0xDE00)"),
    ] {
        let command = command(path);

        assert!(command.contains(&format!("takeown /F {written} /A;")), "{command}");
        assert!(command.contains(&format!("SetAccessControl({written}, ")), "{command}");
    }
}

/// A Windows path need not be valid Unicode.
#[skuld::test]
fn a_path_that_is_not_unicode_is_named_as_it_is() {
    let path: Vec<u16> = "C:\\".encode_utf16().chain([0xD800]).collect();

    assert!(restoring_command(&path, "D:P").contains(r"takeown /F ('C:\' + [char]0xD800) /A;"));
}

/// The time in the new name keeps it apart from a folder moved aside before.
#[skuld::test]
fn the_command_that_moves_a_folder_aside_names_it_by_the_time() {
    for (path, written) in [
        (r"C:\ProgramData\Goetia", r"'C:\ProgramData\Goetia'"),
        (r"C:\$x\Goetia", r"('C:\' + [char]0x0024 + 'x\Goetia')"),
    ] {
        let path: Vec<u16> = path.encode_utf16().collect();
        assert_eq!(
            moving_aside_command(&path),
            format!(
                "powershell -NoProfile -Command \"[System.IO.Directory]::Move({written}, {written} + '.old-' + \
                 [DateTime]::Now.ToString('yyyyMMdd-HHmmss'))\""
            )
        );
    }
}

/// Without `/A`, `takeown` makes the person who runs the command the owner, never Administrators.
#[skuld::test]
fn the_command_that_takes_a_folder_and_moves_it_aside_does_so_in_that_order() {
    for (path, written) in [
        (r"C:\ProgramData\Goetia", r"'C:\ProgramData\Goetia'"),
        (r"C:\$x\Goetia", r"('C:\' + [char]0x0024 + 'x\Goetia')"),
    ] {
        let path: Vec<u16> = path.encode_utf16().collect();
        assert_eq!(
            taking_and_moving_aside_command(&path),
            format!(
                "powershell -NoProfile -Command \"takeown /F {written}; \
                 [AppDomain]::CurrentDomain.SetData('acl', [System.Security.AccessControl.DirectorySecurity]::new()); \
                 [AppDomain]::CurrentDomain.GetData('acl').SetSecurityDescriptorSddlForm(\
                 'D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)', 'Access'); \
                 [System.IO.Directory]::SetAccessControl({written}, [AppDomain]::CurrentDomain.GetData('acl')); \
                 [System.IO.Directory]::Move({written}, {written} + '.old-' + \
                 [DateTime]::Now.ToString('yyyyMMdd-HHmmss'))\""
            )
        );
    }
}
