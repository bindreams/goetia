//! Windows account resolution and logon-right provisioning.
//!
//! Identity resolution is effectful (`spec::User -> backend::Identity`): a
//! Windows SID needs `LookupAccountSidW`, so it cannot happen inside the
//! pure generator (`generate::registration`) — see the crate-level design
//! notes on this (`backend::Identity`'s doc comment).
//!
//! **A real account needs a logon right.** `CreateServiceW` succeeds
//! without `SeServiceLogonRight`, and the service's first start then fails with error 1069
//! (`ERROR_SERVICE_LOGON_FAILED`) — install reports success, boot fails silently. A task's
//! first start without `SeBatchLogonRight` starts nothing and raises nothing.
//! `sc.exe` does not grant either. [`grant_logon_right`] grants
//! one via `LsaAddAccountRights`, idempotently (adding a right an account
//! already has is not an error) — `LocalSystem` is exempt (see `resolve`'s
//! caller in `manager.rs`), and neither reference repo (`hole`, `wsm`) has
//! solved this for any other account.

use windows_sys::Wdk::Storage::FileSystem::RtlCreateServiceSid;
use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_INVALID_SID, ERROR_NONE_MAPPED, LocalFree, UNICODE_STRING,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaAddAccountRights, LsaClose, LsaFreeMemory,
    LsaNtStatusToWinError, LsaOpenPolicy, LsaQueryInformationPolicy, POLICY_ACCOUNT_DOMAIN_INFO, POLICY_CREATE_ACCOUNT,
    POLICY_LOOKUP_NAMES, POLICY_VIEW_LOCAL_INFORMATION, PolicyAccountDomainInformation,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::Security::{
    LookupAccountNameW, LookupAccountSidW, PSID, SidTypeAlias, SidTypeComputer, SidTypeDeletedAccount, SidTypeDomain,
    SidTypeGroup, SidTypeLabel, SidTypeLogonSession, SidTypeUser, SidTypeWellKnownGroup,
};

use crate::backend::Identity;
use crate::backend::scm::generate::virtual_service_name;
use crate::backend::scm::sid::{Sid, copy_sid, is_whole_sid, sid_display};
use crate::backend::scm::task_xml::builtin_sid;
use crate::backend::scm::wide::wide_null;
use crate::backend::scm::win32::win32_status;
use crate::error::{AccountFault, AccountKey, BoxError, Error, PromptAbsence, PromptError, Result};
use crate::spec::{AccountId, DaemonKind, Id, User, windows_builtin};

mod remembered;
pub(in crate::backend::scm) use remembered::Remembered;
#[cfg(test)]
pub(in crate::backend::scm) use remembered::remembered_tests::Stated;

// resolve =============================================================================================================

/// `spec::User -> backend::Identity`, per the design spec's "Windows
/// accounts" section. `User::Root` resolves to an empty (unused) `user`:
/// `generate::registration` maps `User::Root` to `account: None`
/// (`LocalSystem`) without consulting `Identity` at all, so nothing here
/// needs to do a lookup for it.
pub fn resolve(user: &User) -> Result<Identity> {
    match user {
        User::Root => Ok(Identity { user: String::new() }),
        User::Name(name) => Ok(Identity { user: name.clone() }),
        User::Id(AccountId::Sid(sid)) => Ok(Identity {
            user: account_name_from_sid_string(sid)?,
        }),
        User::Id(AccountId::Uid(uid)) => Err(Error::AccountLookup {
            what: AccountFault::UidOnWindows { uid: *uid },
            source: None,
        }),
    }
}

/// What an account lookup was handed: `value`, and the spec field it came from, where it came from one.
#[derive(Debug, Clone)]
struct Subject {
    field: Option<&'static str>,
    value: String,
}

impl Subject {
    fn new(field: Option<&'static str>, value: &str) -> Self {
        Self {
            field,
            value: value.to_owned(),
        }
    }

    /// The value under its field, or under `noun` where it has none. It is plain; the report escapes it. No account
    /// stands alone in backticks, since a daemon can have its name and would then pass for named
    /// (`Error::names_daemon`).
    fn under(&self, noun: &str) -> String {
        match self.field {
            Some(field) => format!("`{field}: {}`", self.value),
            None => format!("{noun} {}", self.value),
        }
    }
}

/// What a lookup was doing with its [`Subject`].
#[derive(Debug, Clone, Copy)]
enum LookupStep {
    /// Looking up an account by its name.
    Name,
    /// Looking up an account by its SID.
    Sid,
    /// Reading a string as a SID.
    ParseSid,
    /// Computing the SID of the virtual account of the service that the subject names.
    VirtualSid,
}

impl LookupStep {
    fn action(self, subject: &Subject) -> String {
        match self {
            LookupStep::Name => format!("look up {}", subject.under("account")),
            LookupStep::Sid => format!("resolve account name for {}", subject.under("SID")),
            LookupStep::ParseSid => format!("parse {} as a SID string", subject.under("SID")),
            LookupStep::VirtualSid => {
                format!("derive the SID of virtual account `NT SERVICE\\{}`", subject.value)
            }
        }
    }
}

/// The failure of a Win32 account lookup that was doing `step` with `subject`. An input the OS cannot take (no
/// such account, a SID it does not accept, a string that is not a SID) is an
/// [`Error::AccountLookup`]; any other code (`ERROR_NOT_ENOUGH_MEMORY`) is an [`Error::Os`].
fn account_error(subject: Subject, step: LookupStep, err: std::io::Error) -> Error {
    let key = match step {
        LookupStep::Name => Some(AccountKey::Name(subject.value.clone())),
        LookupStep::Sid => Some(AccountKey::Sid(subject.value.clone())),
        LookupStep::ParseSid | LookupStep::VirtualSid => None,
    };
    match (err.raw_os_error().map(|code| code as u32), key) {
        (Some(ERROR_NONE_MAPPED), Some(account)) => Error::AccountLookup {
            what: AccountFault::NotFound {
                account,
                refusal: Some(err),
            },
            source: None,
        },
        (Some(ERROR_NONE_MAPPED | ERROR_INVALID_SID | ERROR_INVALID_PARAMETER), _) => refused_input(subject, step, err),
        _ => Error::os(step.action(&subject), err),
    }
}

/// The refusal of a value that no Windows call takes, such as one that holds a NUL.
fn refused_input(subject: Subject, step: LookupStep, cause: impl Into<BoxError>) -> Error {
    let failed = |account| AccountFault::LookupFailed { account };
    Error::AccountLookup {
        what: match step {
            LookupStep::Name => failed(AccountKey::Name(subject.value)),
            LookupStep::Sid => failed(AccountKey::Sid(subject.value)),
            LookupStep::ParseSid => AccountFault::NotASid {
                value: match subject.field {
                    Some(field) => format!("{field}: {}", subject.value),
                    None => subject.value,
                },
            },
            LookupStep::VirtualSid => failed(AccountKey::Name(format!(r"NT SERVICE\{}", subject.value))),
        },
        source: Some(cause.into()),
    }
}

// password ============================================================================================================

/// What a [`PasswordPrompt`] is asked for: the password of real user `account`, whose SID is `sid`, which daemon
/// `id`, a `kind`, is about to be registered to run as. `account` is unescaped and spelled as the daemon's definition
/// spells it: a `user.name` as written, a task's `user.id` the SID string, and a service's `user.id` the name it
/// resolves to. `sid` is the account's, so every spelling of one account has the same: the manager asks once per SID.
pub struct PasswordRequest<'a> {
    pub account: &'a str,
    pub sid: &'a [u8],
    pub id: &'a Id,
    pub kind: DaemonKind,
}

/// Asks a person for a real account's password when `GOETIA_SERVICE_PASSWORD` is unset; see
/// [`Scm::with_password_prompt`](super::Scm::with_password_prompt), which asks it once per account.
pub trait PasswordPrompt: Send + Sync {
    /// The password of `request.account`, asked before anything of the daemon is written. If the person stops the
    /// prompt, returns [`PromptError::Cancelled`] to leave this account without a password and go on, or
    /// [`PromptError::Interrupted`] to stop the whole command. An interrupt wins: a prompt that also fails returns
    /// `Interrupted`.
    fn ask(&self, request: &PasswordRequest<'_>) -> std::result::Result<String, PromptError>;
}

/// Who answers for a password the variable does not give: a prompt, or why there is none.
pub(in crate::backend::scm) type Prompt<'a> = std::result::Result<&'a Remembered, PromptAbsence>;

/// A value a write needs that a person may have to give. Only [`Answer::Known`] carries it, so `install`, `enable` and
/// `disable` do not write from a read made before goetia waited for a person.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::backend::scm) enum Answer<T> {
    /// Got without waiting for anyone.
    Known(T),
    /// A person was asked and answered. What was read before may be old: read again, and ask again, which is then
    /// [`Answer::Known`].
    Asked,
}

/// Asks `prompt` for `request`, with its error as this account's.
fn ask(prompt: &Remembered, request: &PasswordRequest<'_>) -> Result<Answer<String>> {
    prompt.ask(request).map_err(|e| {
        let (account, kind) = (request.account.to_owned(), request.kind);
        match e {
            PromptError::Cancelled => Error::PromptCancelled { account, kind },
            PromptError::Interrupted => Error::PromptInterrupted { account, kind },
            PromptError::Failed(source) => Error::PromptFailed { account, kind, source },
        }
    })
}

/// The password of real user `account`, which daemon `id` of `kind` runs as: `GOETIA_SERVICE_PASSWORD`, read fresh
/// at every write so a rotated password takes effect without a process restart, else `prompt`'s answer, asked with
/// the account's SID, which `sid` gives and is called for only then. [`Answer::Asked`] when that waited for a person;
/// the variable never does. [`Error::PasswordRequired`] when neither gives one. A password is never read from
/// `goetia.yaml`, and built-in and virtual accounts are never given one: the caller does not ask for theirs.
///
/// A variable that is set but not valid Unicode (Windows variables are UTF-16 and can carry unpaired
/// surrogates) is [`Error::InvalidPassword`], and nothing is asked: it is set, and downgrading it to "no
/// password" would report a cause that is not the real one.
pub(in crate::backend::scm) fn password(
    prompt: Prompt<'_>,
    account: &str,
    id: &Id,
    kind: DaemonKind,
    sid: impl FnOnce() -> Result<Sid>,
) -> Result<Answer<String>> {
    password_from(std::env::var(PASSWORD_VARIABLE), prompt, account, id, kind, sid)
}

/// The password `GOETIA_SERVICE_PASSWORD` holds, or `None` when it is unset.
#[cfg(any(test, feature = "testing"))]
pub(in crate::backend::scm) fn variable_password() -> Result<Option<String>> {
    variable_from(std::env::var(PASSWORD_VARIABLE))
}

/// Sees to it, ahead of an install, that its writes will have the password of `name`, the account daemon `id` of `kind`
/// runs as: asks `prompt` for it as [`password`] would, so that they take the answer again without asking, and fails as
/// [`password`] would when nothing gives one.
///
/// Does nothing when the variable gives a password, or when `account` finds no user to ask for: a service account, or
/// one the write refuses. Otherwise `writes` says whether the install writes, and only one that does goes on. A
/// `writes` that fails counts as a write when somebody can be asked: it reads without the lock, and the read under
/// it reports. When nobody can be, the install goes on, and that read decides. An install that writes also fails
/// when the lookup or the ask fails; a failed `writes` is reported first ([`Error::Both`]).
pub(in crate::backend::scm) fn ask_ahead(
    prompt: Prompt<'_>,
    name: &str,
    id: &Id,
    kind: DaemonKind,
    account: impl FnOnce() -> Result<DaemonAccount>,
    writes: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    ask_ahead_from(
        std::env::var(PASSWORD_VARIABLE),
        prompt,
        name,
        id,
        kind,
        account,
        writes,
    )
}

const PASSWORD_VARIABLE: &str = "GOETIA_SERVICE_PASSWORD";

/// The password the variable's lookup `var` gives, or `None` when it is unset.
fn variable_from(var: std::result::Result<String, std::env::VarError>) -> Result<Option<String>> {
    match var {
        Ok(password) => Ok(Some(password)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        // The `VarError` is not the source: its `Display` quotes the value, which is the password.
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::InvalidPassword {
            variable: PASSWORD_VARIABLE.to_string(),
        }),
    }
}

/// [`password`] over the variable's lookup `var`.
fn password_from(
    var: std::result::Result<String, std::env::VarError>,
    prompt: Prompt<'_>,
    account: &str,
    id: &Id,
    kind: DaemonKind,
    sid: impl FnOnce() -> Result<Sid>,
) -> Result<Answer<String>> {
    if let Some(password) = variable_from(var)? {
        return Ok(Answer::Known(password));
    }
    match prompt {
        Ok(prompt) => ask(
            prompt,
            &PasswordRequest {
                account,
                sid: &sid()?,
                id,
                kind,
            },
        ),
        Err(absence) => Err(Error::PasswordRequired {
            account: account.to_owned(),
            kind,
            absence,
        }),
    }
}

/// [`ask_ahead`] over the variable's lookup `var`.
fn ask_ahead_from(
    var: std::result::Result<String, std::env::VarError>,
    prompt: Prompt<'_>,
    name: &str,
    id: &Id,
    kind: DaemonKind,
    account: impl FnOnce() -> Result<DaemonAccount>,
    writes: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    // The writes have their password, so nothing is read.
    if var.is_ok() {
        return Ok(());
    }
    let user = match account() {
        Ok(DaemonAccount::User(user)) => Ok(user),
        Ok(DaemonAccount::Service(_)) | Err(Error::AccountLookup { .. }) => return Ok(()),
        // The write would need the same lookup, so an install that writes fails here: that keeps the prompt out from
        // under the lock.
        Err(e) => Err(e),
    };
    let can_ask = prompt.is_ok() && matches!(var, Err(std::env::VarError::NotPresent));
    // Read without the lock, so another install may be mid-change: an error asks, and the read under the lock
    // decides and reports.
    let read = match writes() {
        Ok(false) => return Ok(()),
        Ok(true) => None,
        Err(_) if !can_ask => return Ok(()),
        Err(e) => Some(e),
    };
    let asked = user.and_then(|user| password_from(var, prompt, name, id, kind, || Ok(user.sid().clone())));
    // The read's failure is why this asked, and may be why the lookup or the ask failed too.
    asked.map(drop).map_err(|e| match read {
        Some(read) => Error::Both {
            first: Box::new(read),
            then: Box::new(e),
        },
        None => e,
    })
}

// SID <-> account name ================================================================================================

/// `ConvertStringSidToSidW` + `LookupAccountSidW`: turn a `user.id` SID
/// string into `DOMAIN\Name` (or bare `Name` for an unqualified/well-known
/// SID), which is how a service's definition spells it — SCM has no SID
/// field.
fn account_name_from_sid_string(sid_str: &str) -> Result<String> {
    resolve_sid_string(sid_str).map(|(_, name, _)| name)
}

/// The SID a `user.id` string spells, the account's name, and its `SID_NAME_USE`.
fn resolve_sid_string(sid_str: &str) -> Result<(Sid, String, i32)> {
    let sid = sid_from_string(sid_str, Some("user.id"))?;
    let (name, use_) = lookup_account_sid(sid.as_ptr() as PSID, Some("user.id"), || sid_str.to_string())?;
    Ok((sid, name, use_))
}

/// The SID that `sid_str` spells (`S-1-5-32-544`), by `ConvertStringSidToSidW`: no account is looked up,
/// so the SID of a deleted account is still a SID. `field` is the spec field it came from, if any.
fn sid_from_string(sid_str: &str, field: Option<&'static str>) -> Result<Sid> {
    let subject = || Subject::new(field, sid_str);
    let wide_sid = wide_null(sid_str).map_err(|e| refused_input(subject(), LookupStep::ParseSid, e))?;
    let mut psid: PSID = std::ptr::null_mut();
    // SAFETY: `wide_sid` is a valid null-terminated wide string; `psid` is a
    // valid out-param. On success, `psid` must be freed with `LocalFree`.
    let ok = unsafe { ConvertStringSidToSidW(wide_sid.as_ptr(), &mut psid) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        return Err(account_error(subject(), LookupStep::ParseSid, err));
    }
    // SAFETY: `ConvertStringSidToSidW` succeeded, so `psid` is a whole SID.
    let sid = unsafe { copy_sid(psid) };
    // SAFETY: `psid` was allocated by `ConvertStringSidToSidW` above and is
    // freed exactly once, after its last use above.
    unsafe {
        LocalFree(psid);
    }
    Ok(sid.expect("ConvertStringSidToSidW writes a valid SID"))
}

/// The SID of the account a task's stored principal names, as Task Scheduler stores it: a SID string as
/// the SID it spells, anything else as an account name, looked up. An error when a name names no account.
pub(in crate::backend::scm) fn sid_of_principal(principal: &str) -> Result<Sid> {
    if principal.starts_with("S-1-") {
        sid_from_string(principal, None)
    } else {
        sid_for_account_name(principal, None).map(|(sid, _kind)| sid)
    }
}

/// The SID of the account a service registered as `account`
/// ([`ScmRegistration::account`](crate::backend::scm::generate::ScmRegistration::account)) runs as: `None` is
/// LocalSystem and a recognised built-in is its well-known SID, neither of which `LookupAccountNameW` resolves by the
/// spelling a definition has; a virtual account (`NT SERVICE\<name>`) is [`virtual_account_sid`], whether or not the
/// service exists; any other account is looked up. A `written` `user.id` is the SID the spec gave, which
/// [`require_user_account`] uses too: the name it resolves to is not looked up. A real user's SID is the one
/// [`require_user_account`] found, which the caller keeps.
pub(crate) fn service_account_sid(account: Option<&str>, written: Option<Written>) -> Result<Sid> {
    if let Some(Written::Sid(sid)) = written {
        return sid_from_string(sid, Some("user.id"));
    }
    let account = account.unwrap_or_default();
    match windows_builtin(account) {
        Some(builtin) => sid_from_string(builtin_sid(builtin), None),
        None => match virtual_service_name(account) {
            Some(service) => virtual_account_sid(service),
            None => sid_for_account_name(account, None).map(|(sid, _kind)| sid),
        },
    }
}

/// The SID of the virtual account of the service named `service` (`NT SERVICE\<service>`), which the system
/// computes from the name by `RtlCreateServiceSid`: the account has the same SID whether or not a service of that
/// name exists, and a lookup of its name finds it only once one does.
fn virtual_account_sid(service: &str) -> Result<Sid> {
    let subject = || Subject::new(None, service);
    let step = LookupStep::VirtualSid;
    let mut wide = wide_null(service).map_err(|e| refused_input(subject(), step, e))?;
    wide.pop();
    let bytes = u16::try_from(wide.len() * 2)
        .map_err(|_| refused_input(subject(), step, std::io::Error::other("the name is too long")))?;
    let name = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_mut_ptr(),
    };
    // `SECURITY_MAX_SID_SIZE`.
    let mut sid = vec![0u8; 68];
    let mut length = sid.len() as u32;
    // SAFETY: `name` points at `wide`, live for the call, `Length` bytes of it; `sid` has `length` writable bytes.
    let status = unsafe { RtlCreateServiceSid(&name, sid.as_mut_ptr().cast(), &mut length) };
    if status != 0 {
        // SAFETY: `LsaNtStatusToWinError` takes a plain `NTSTATUS` value and cannot fail.
        let win32 = unsafe { LsaNtStatusToWinError(status) };
        return Err(account_error(
            subject(),
            step,
            std::io::Error::from_raw_os_error(win32 as i32),
        ));
    }
    sid.truncate(length as usize);
    if is_whole_sid(&sid) {
        Ok(sid)
    } else {
        Err(Error::os(
            step.action(&subject()),
            std::io::Error::other("the SID it wrote is not a whole SID"),
        ))
    }
}

/// The domain-qualified name of the account a binary SID names. An error when the bytes are not
/// a SID or no account has it (a deleted account's SID still appears in ACLs).
pub(crate) fn account_name_of_sid(sid: &[u8]) -> Result<String> {
    // `is_whole_sid` checks the length the SID's own sub-authority count implies, which the lookup
    // would otherwise read past a short slice to find out.
    if !is_whole_sid(sid) {
        return Err(Error::AccountLookup {
            what: AccountFault::NotASid {
                value: format!("{sid:?}"),
            },
            source: None,
        });
    }
    lookup_account_sid(sid.as_ptr() as PSID, None, || sid_display(sid)).map(|(name, _)| name)
}

/// A pointer to `buf` for a Win32 call that takes its length alongside, null while it is empty:
/// the first call of a sizing loop passes no buffer and a zero length.
fn buf_ptr<T>(buf: &mut [T]) -> *mut T {
    if buf.is_empty() {
        std::ptr::null_mut()
    } else {
        buf.as_mut_ptr()
    }
}

/// Runs a Win32 account lookup that fills two buffers, until it has both. `call` gets each buffer
/// (null while empty) with its length beside it, which it lowers to what it wrote on success or
/// raises to what it needs on `ERROR_INSUFFICIENT_BUFFER`; `step` is what the lookup was doing with
/// `subject`, for an error. A lookup that needs more grows the buffers to the lengths it reported, and
/// one whose lengths did not grow would change nothing, so that is an [`Error::Os`]. A success whose
/// lengths do not fit the buffers, or whose first buffer is empty, is one too: a lookup always
/// writes its name or SID. A failure of any other kind goes to [`account_error`]. The buffers come
/// back cut to the lengths written.
fn lookup_growing<T: Copy + Default>(
    subject: impl FnOnce() -> Subject,
    step: LookupStep,
    mut call: impl FnMut(*mut T, &mut u32, *mut u16, &mut u32) -> std::io::Result<()>,
) -> Result<(Vec<T>, Vec<u16>)> {
    let mut first: Vec<T> = Vec::new();
    let mut domain: Vec<u16> = Vec::new();
    loop {
        let mut first_len = first.len() as u32;
        let mut domain_len = domain.len() as u32;
        match call(
            buf_ptr(&mut first),
            &mut first_len,
            buf_ptr(&mut domain),
            &mut domain_len,
        ) {
            Ok(()) => {
                let (first_len, domain_len) = (first_len as usize, domain_len as usize);
                if first_len == 0 || first_len > first.len() || domain_len > domain.len() {
                    let reported = format!(
                        "unexpected lengths {first_len} and {domain_len} for buffers of {} and {}",
                        first.len(),
                        domain.len()
                    );
                    return Err(Error::os(step.action(&subject()), std::io::Error::other(reported)));
                }
                first.truncate(first_len);
                domain.truncate(domain_len);
                return Ok((first, domain));
            }
            Err(err) if err.raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER as i32) => {
                let (needed_first, needed_domain) = (first_len as usize, domain_len as usize);
                if needed_first <= first.len() && needed_domain <= domain.len() {
                    return Err(Error::os(step.action(&subject()), err));
                }
                // A buffer never shrinks: a lookup that reports a smaller length for one buffer than
                // it was given still needs the other grown.
                first.resize(needed_first.max(first.len()), T::default());
                domain.resize(needed_domain.max(domain.len()), 0);
            }
            Err(err) => return Err(account_error(subject(), step, err)),
        }
    }
}

/// The account `psid` names, and its `SID_NAME_USE`. `sid_str` writes the SID for an error, and runs
/// only for one; `field` is the spec field the SID came from, if any.
fn lookup_account_sid(
    psid: PSID,
    field: Option<&'static str>,
    sid_str: impl FnOnce() -> String,
) -> Result<(String, i32)> {
    let subject = || Subject {
        field,
        value: sid_str(),
    };
    let mut use_ = 0;
    let (name, domain) = lookup_growing(subject, LookupStep::Sid, |name, name_len, domain, domain_len| {
        // SAFETY: each buffer is null with a zero length or has exactly the length passed beside it;
        // the length and `use_` out-params are valid lvalues.
        win32_status(unsafe {
            LookupAccountSidW(std::ptr::null(), psid, name, name_len, domain, domain_len, &mut use_)
        })
    })?;
    let name = String::from_utf16_lossy(&name);
    let domain = String::from_utf16_lossy(&domain);
    let name = if domain.is_empty() {
        name
    } else {
        format!(r"{domain}\{name}")
    };
    Ok((name, use_))
}

/// The SID `bytes` start with, cut to the length its own sub-authority count gives. `None` when
/// `bytes` is not a whole SID, or is shorter than that.
fn whole_sid_prefix(mut bytes: Vec<u8>) -> Option<Sid> {
    let len = 8 + 4 * usize::from(*bytes.get(1)?);
    if len > bytes.len() {
        return None;
    }
    bytes.truncate(len);
    is_whole_sid(&bytes).then_some(bytes)
}

/// What a `SID_NAME_USE` other than a user is, for [`require_user_account`]'s refusal.
#[allow(non_upper_case_globals)] // windows-sys spells `SID_NAME_USE` values in CamelCase.
fn name_use_kind(use_: i32) -> &'static str {
    match use_ {
        SidTypeGroup => "a group",
        SidTypeDomain => "a domain",
        SidTypeAlias => "a local group",
        SidTypeWellKnownGroup => "a well-known group",
        SidTypeDeletedAccount => "a deleted account",
        SidTypeComputer => "a computer",
        SidTypeLabel => "an integrity label",
        SidTypeLogonSession => "a logon session",
        _ => "of no known kind",
    }
}

/// The account `account_name` names, by `LookupAccountNameW`: the reverse of
/// [`account_name_from_sid_string`], needed because [`LsaAddAccountRights`] takes a `PSID`, not a name.
/// Returns the SID bytes — the pointer `LsaAddAccountRights` needs is
/// `sid.as_ptr()`, valid exactly as long as the returned `Vec` is — and the
/// `SID_NAME_USE` of what the name names. It refuses nothing by kind: a group
/// or a domain resolves too.
///
/// `.\name` is an account of this machine only ([`named_account`]).
///
/// `field` is the spec field `account_name` came from, if any.
pub(crate) fn sid_for_account_name(account_name: &str, field: Option<&'static str>) -> Result<(Sid, i32)> {
    named_account(account_name, account_domain, |name| {
        lookup_account_name(name, || Subject::new(field, account_name))
    })
}

/// [`sid_for_account_name`] over `look_up`, which looks one name up as `LookupAccountNameW` takes it, and `machine`,
/// which gives this machine's account domain.
///
/// `LookupAccountNameW` does not take `.\name`, and finds the bare `name` in a wider scope too: `NT AUTHORITY`'s
/// `LocalService`, or the user of the domain the machine is in. So `.\name` is looked up as `<account domain>\name`.
/// Windows lets a local user have the computer's name, and the bare name is then the machine, a domain: a bare name
/// that is a domain is looked up once more as `.\name`, and stays the domain when no account has that name.
fn named_account(
    account_name: &str,
    machine: impl FnOnce() -> Result<String>,
    mut look_up: impl FnMut(&str) -> Result<(Sid, i32)>,
) -> Result<(Sid, i32)> {
    if let Some(name) = account_name.strip_prefix(r".\") {
        return look_up(&format!(r"{}\{name}", machine()?));
    }
    let found = look_up(account_name)?;
    if found.1 != SidTypeDomain || account_name.contains(['\\', '@']) {
        return Ok(found);
    }
    let local = known_account(look_up(&format!(r"{}\{account_name}", machine()?)))?;
    Ok(local.unwrap_or(found))
}

/// `LookupAccountNameW` of `account_name`: the SID and `SID_NAME_USE` of what it names. `subject` is what
/// an error names.
fn lookup_account_name(account_name: &str, subject: impl Fn() -> Subject) -> Result<(Sid, i32)> {
    let wide_name = wide_null(account_name).map_err(|e| refused_input(subject(), LookupStep::Name, e))?;
    let mut use_ = 0;
    let (bytes, _domain) = lookup_growing(&subject, LookupStep::Name, |sid, sid_len, domain, domain_len| {
        // SAFETY: `wide_name` is a valid null-terminated wide string; each buffer is null with a zero
        // length or has exactly the length passed beside it (bytes for the SID, units for the domain);
        // the length and `use_` out-params are valid lvalues.
        win32_status(unsafe {
            LookupAccountNameW(
                std::ptr::null(),
                wide_name.as_ptr(),
                sid as PSID,
                sid_len,
                domain,
                domain_len,
                &mut use_,
            )
        })
    })?;
    let sid = whole_sid_prefix(bytes).ok_or_else(|| {
        let wrong = std::io::Error::other("the SID it wrote is not a whole SID");
        Error::os(LookupStep::Name.action(&subject()), wrong)
    })?;
    Ok((sid, use_))
}

// user accounts only ==================================================================================================

/// An account [`require_user_account`] found to be a user account. Only that function builds one, so a grant that
/// takes one acts on the SID that was checked.
#[derive(Debug)]
pub struct UserAccount {
    sid: Sid,
    name: String,
}

impl UserAccount {
    /// The SID of the account.
    pub fn sid(&self) -> &Sid {
        &self.sid
    }
}

/// The account a daemon runs as, looked up: what a gate grants rights to and what the check of its own `logs:`
/// trusts.
#[derive(Debug)]
pub(crate) enum DaemonAccount {
    /// A user account, which [`require_user_account`] checked.
    User(UserAccount),
    /// An account that is no user (LocalSystem, a built-in, a virtual account), which needs no password and is
    /// granted no right.
    Service(Sid),
}

impl DaemonAccount {
    pub(crate) fn sid(&self) -> &Sid {
        match self {
            DaemonAccount::User(user) => user.sid(),
            DaemonAccount::Service(sid) => sid,
        }
    }

    /// The name SCM is given for this account, which the service's definition spells `spelled`: a user's own name, any
    /// other account as spelled.
    pub(crate) fn service_name<'a>(&'a self, spelled: Option<&'a str>) -> Option<&'a str> {
        match self {
            DaemonAccount::User(user) => Some(&user.name),
            DaemonAccount::Service(_) => spelled,
        }
    }
}

/// The account of a spec, as the user wrote it.
#[derive(Clone, Copy, Debug)]
pub enum Written<'a> {
    /// `user.name`.
    Name(&'a str),
    /// `user.id`, a SID string.
    Sid(&'a str),
}

/// Refuses `account` unless it names a user account, and returns the SID it found and the name Windows gives that SID
/// (`DOMAIN\Name`), which is the same for every spelling of the account and which SCM takes: it refuses a bare name. A
/// `SeServiceLogonRight` granted to a group, a domain or a machine would reach every account in it,
/// and the right is what installing a service that runs as `account` grants. `written` is what the
/// user wrote, for the refusal to quote; `None` names `account`. A `user.id` is resolved from the
/// SID string, so its kind and its SID are those of the SID the user wrote, not of whatever
/// `account` resolves to by name; any other `account` is looked up by name. Either way it changes
/// nothing.
pub fn require_user_account(account: &str, written: Option<Written>) -> Result<UserAccount> {
    let (field, value) = match written {
        Some(Written::Name(name)) => (Some("user.name"), name),
        Some(Written::Sid(sid)) => (Some("user.id"), sid),
        None => (None, account),
    };
    let (sid, name, use_) = match written {
        Some(Written::Sid(sid_str)) => resolve_sid_string(sid_str).map(|(sid, name, use_)| (sid, Some(name), use_))?,
        _ => {
            let (sid, use_) = sid_for_account_name(account, field)?;
            (sid, None, use_)
        }
    };
    if use_ == SidTypeUser {
        let name = match name {
            Some(name) => name,
            None => account_name_of_sid(&sid)?,
        };
        return Ok(UserAccount { sid, name });
    }
    Err(Error::AccountLookup {
        what: AccountFault::NotAUser {
            subject: Subject::new(field, value).under("account"),
            kind: name_use_kind(use_),
        },
        source: None,
    })
}

// Whose registration ==================================================================================================

/// Whether the account a daemon is registered for is the one its blob's user names ([`compared`]).
#[derive(Debug, PartialEq, Eq)]
pub(in crate::backend::scm) enum AccountMatch {
    /// The same account, by its SID, however the two are spelled.
    Same,
    /// Another account, of this SID, or the blob's user names none.
    Other(Sid),
    /// The registration names no account.
    Missing,
}

/// Compares the account a registration names as `registered` with the blob's user, whose definition spells it `named`
/// and whose spec wrote it as `written`. `lookup` finds the SID of either, given `written` for the blob's and `None`
/// for the registration's. An error when a lookup fails for another reason than "no such account": whether the two
/// differ is then not known.
pub(in crate::backend::scm) fn compared(
    registered: &str,
    named: &str,
    written: Option<Written<'_>>,
    lookup: impl Fn(&str, Option<Written<'_>>) -> Result<Sid>,
) -> Result<AccountMatch> {
    let Some(registered) = known_account(lookup(registered, None))? else {
        return Ok(AccountMatch::Missing);
    };
    let named = known_account(lookup(named, written))?;
    Ok(if named.as_ref() == Some(&registered) {
        AccountMatch::Same
    } else {
        AccountMatch::Other(registered)
    })
}

/// What the lookup of an account found, `None` when the system says no such account exists. Any other failure of the
/// lookup is the error.
pub(in crate::backend::scm) fn known_account<T>(lookup: Result<T>) -> Result<Option<T>> {
    match lookup {
        Ok(found) => Ok(Some(found)),
        Err(Error::AccountLookup { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// How a definition shows the account `text` of a registration that names no account ([`AccountMatch::Missing`]).
pub(in crate::backend::scm) fn unmapped(text: &str) -> String {
    format!("{text} (no such account)")
}

// Logon rights ========================================================================================================

fn nt_error(context: &str, status: i32) -> Error {
    // SAFETY: `LsaNtStatusToWinError` takes a plain `NTSTATUS` value and
    // cannot fail.
    let win32 = unsafe { LsaNtStatusToWinError(status) };
    Error::os(context, std::io::Error::from_raw_os_error(win32 as i32))
}

/// The machine's local security policy, open until this is dropped.
struct Policy(LSA_HANDLE);

impl Policy {
    /// Opens it for `access`; `purpose` says what for, in an error.
    fn open(access: i32, purpose: impl FnOnce() -> String) -> Result<Policy> {
        let mut handle: LSA_HANDLE = 0;
        let object_attributes = LSA_OBJECT_ATTRIBUTES::default();
        // SAFETY: `object_attributes` is a valid, zeroed `LSA_OBJECT_ATTRIBUTES`
        // (per its own `Default` impl); `systemname: null` targets the local
        // system; `handle` is a valid out-param.
        let status = unsafe { LsaOpenPolicy(std::ptr::null(), &object_attributes, access as u32, &mut handle) };
        if status != 0 {
            return Err(nt_error(
                &format!("open the local security policy to {}", purpose()),
                status,
            ));
        }
        Ok(Policy(handle))
    }
}

impl Drop for Policy {
    fn drop(&mut self) {
        // SAFETY: `open` opened the handle, and it is closed here alone.
        unsafe {
            LsaClose(self.0);
        }
    }
}

/// The name of the domain this machine's own accounts are in: the computer's, or on a domain controller the domain's.
/// Any user may read it.
fn account_domain() -> Result<String> {
    const PURPOSE: &str = "read the name of this machine's account domain";
    let policy = Policy::open(POLICY_VIEW_LOCAL_INFORMATION, || PURPOSE.to_owned())?;
    let mut info: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: `policy` is open; `info` is a valid out-param.
    let status = unsafe { LsaQueryInformationPolicy(policy.0, PolicyAccountDomainInformation, &mut info) };
    if status != 0 {
        return Err(nt_error(PURPOSE, status));
    }
    // SAFETY: on success `info` points at a `POLICY_ACCOUNT_DOMAIN_INFO`, whose name is `Length` bytes of UTF-16 at
    // `Buffer`; both are live until freed below, which is once, after the last read.
    unsafe {
        let name = (*info.cast::<POLICY_ACCOUNT_DOMAIN_INFO>()).DomainName;
        let units = std::slice::from_raw_parts(name.Buffer, usize::from(name.Length) / 2);
        let domain = String::from_utf16_lossy(units);
        LsaFreeMemory(info);
        Ok(domain)
    }
}

/// A logon right an install grants the account its daemon runs as: what the account must hold for
/// Windows to start the daemon under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Right {
    /// To log on as a service: a service run as a real account.
    Service,
    /// To log on as a batch job: a Task Scheduler task run as a real account. Without it a task's
    /// first start starts nothing and raises nothing.
    Batch,
}

impl Right {
    /// The right's name, as `LsaAddAccountRights` takes it.
    pub fn name(self) -> &'static str {
        match self {
            Right::Service => "SeServiceLogonRight",
            Right::Batch => "SeBatchLogonRight",
        }
    }
}

/// Grant `user` `right`, via `LsaAddAccountRights`. Idempotent: an
/// account that already has the right is unaffected, so this is safe to
/// call again on a later install of the same account. `user` is the account [`require_user_account`]
/// checked; the grant does no lookup of its own.
pub fn grant_logon_right(user: &UserAccount, right: Right) -> Result<()> {
    let UserAccount { sid: sid_buf, name } = user;
    let right_name = right.name();
    let policy = Policy::open(POLICY_CREATE_ACCOUNT | POLICY_LOOKUP_NAMES, || {
        format!("grant {right_name} to account {name}")
    })?;

    // `LSA_UNICODE_STRING::Length`/`MaximumLength` are byte counts.
    let mut right_text: Vec<u16> = right_name.encode_utf16().collect();
    let right_len = right_text.len();
    let right = LSA_UNICODE_STRING {
        Length: (right_len * 2) as u16,
        MaximumLength: (right_len * 2) as u16,
        Buffer: right_text.as_mut_ptr(),
    };

    // SAFETY: `policy` was opened with `POLICY_CREATE_ACCOUNT`;
    // `sid_buf` is a valid `PSID` buffer live for this call; `right` points
    // into `right_text`, which outlives this call.
    let add_status = unsafe { LsaAddAccountRights(policy.0, sid_buf.as_ptr() as PSID, &right, 1) };

    if add_status != 0 {
        return Err(nt_error(&format!("grant {right_name} to account {name}"), add_status));
    }
    Ok(())
}

#[cfg(test)]
#[path = "identity_tests.rs"]
pub(in crate::backend::scm) mod identity_tests;
