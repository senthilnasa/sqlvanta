//! Sign-in methods. Which engine offers what is decided in one table here.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::profile::{ConnectionProfile, EngineKind, SslMode};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    /// The server's own user name and password.
    #[default]
    Password,
    /// A directory password the server checks itself (LDAP, PAM, RADIUS):
    /// it is sent as it is, so only inside TLS or SSH.
    Ldap,
    /// Kerberos ticket of the signed-in user (GSSAPI / SSPI).
    Kerberos,
    /// The signed-in Windows user (SQL Server integrated security).
    Windows,
    /// A Windows domain user and password (NTLM).
    Ntlm,
    /// AWS RDS / Aurora IAM database authentication.
    AwsIam,
    /// Microsoft Entra ID with a token from the Azure CLI.
    EntraCli,
    /// Microsoft Entra ID with the device-code sign-in.
    EntraDevice,
    /// Google Cloud SQL IAM database authentication.
    GoogleIam,
}

/// The table: what each engine can sign in with. An engine added later only
/// needs a row here (and the connect code of its driver).
const METHODS: &[(EngineKind, &[AuthKind])] = {
    use AuthKind::*;
    &[
        (EngineKind::MySql, &[Password, Ldap, AwsIam, EntraCli, EntraDevice, GoogleIam]),
        (EngineKind::Postgres, &[Password, Ldap, Kerberos, AwsIam, EntraCli, EntraDevice, GoogleIam]),
        (EngineKind::SqlServer, &[Password, Windows, Ntlm, EntraCli, EntraDevice]),
        (EngineKind::Sqlite, &[Password]),
        (EngineKind::MongoDb, &[Password]),
        (EngineKind::Redis, &[Password]),
    ]
};

/// The methods of `engine` that work on this computer.
pub fn methods(engine: EngineKind) -> Vec<AuthKind> {
    let all = METHODS.iter().find(|(e, _)| *e == engine).map_or(&[AuthKind::Password][..], |(_, m)| *m);
    all.iter().copied().filter(|a| a.available()).collect()
}

impl AuthKind {
    const KEYS: [(AuthKind, &'static str); 9] = [
        (AuthKind::Password, "password"),
        (AuthKind::Ldap, "ldap"),
        (AuthKind::Kerberos, "kerberos"),
        (AuthKind::Windows, "windows"),
        (AuthKind::Ntlm, "ntlm"),
        (AuthKind::AwsIam, "aws_iam"),
        (AuthKind::EntraCli, "entra_cli"),
        (AuthKind::EntraDevice, "entra_device"),
        (AuthKind::GoogleIam, "google_iam"),
    ];

    /// The name used in URLs and files.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::KEYS.iter().find(|(_, k)| k.eq_ignore_ascii_case(key)).map(|(a, _)| *a)
    }

    /// Windows sign-in needs the Windows libraries.
    pub fn available(self) -> bool {
        cfg!(windows) || !matches!(self, AuthKind::Windows | AuthKind::Ntlm)
    }

    pub fn label(self, engine: EngineKind) -> &'static str {
        match self {
            AuthKind::Password if engine == EngineKind::SqlServer => "SQL Server password",
            AuthKind::Password => "Password",
            AuthKind::Ldap if engine == EngineKind::Postgres => "LDAP / PAM / RADIUS password",
            AuthKind::Ldap => "LDAP / PAM (cleartext plugin)",
            AuthKind::Kerberos => "Kerberos (GSSAPI / SSPI)",
            AuthKind::Windows => "Windows (current user)",
            AuthKind::Ntlm => "Windows user and password (NTLM)",
            AuthKind::AwsIam => "AWS IAM (RDS / Aurora)",
            AuthKind::EntraCli => "Microsoft Entra ID (Azure CLI)",
            AuthKind::EntraDevice => "Microsoft Entra ID (device code)",
            AuthKind::GoogleIam => "Google Cloud SQL IAM",
        }
    }

    /// One line under the choice in the connection dialog.
    pub fn help(self, engine: EngineKind) -> &'static str {
        match self {
            AuthKind::Password => "",
            AuthKind::Ldap if engine == EngineKind::Postgres => {
                "For pg_hba.conf methods ldap, pam and radius. The password itself is sent, only inside TLS or an SSH tunnel."
            }
            AuthKind::Ldap => {
                "Uses mysql_clear_password. The password itself is sent, only inside TLS or an SSH tunnel. The server's certificate must be checked (a Verify mode), except on this computer."
            }
            AuthKind::Kerberos if cfg!(windows) => "Uses your Windows domain logon (SSPI). The user name is the database role.",
            AuthKind::Kerberos => "Uses your Kerberos ticket (kinit) and the system's GSSAPI library. The user name is the database role.",
            AuthKind::Windows => "Signs in as the Windows user running SQLvanta.",
            AuthKind::Ntlm => "Write the user as DOMAIN\\user.",
            AuthKind::AwsIam => "A 15-minute token is signed with your AWS credentials. The user name is the database user. TLS is required.",
            AuthKind::EntraCli => "A token from `az login`. The user name is the Entra user or group name the database knows. TLS is required.",
            AuthKind::EntraDevice => "You sign in in a browser with a code. Tokens are kept in memory only. TLS is required.",
            AuthKind::GoogleIam => "A token from gcloud or a service-account key file. The user name is the IAM database user. TLS is required.",
        }
    }

    pub fn uses_password(self) -> bool {
        matches!(self, AuthKind::Password | AuthKind::Ldap | AuthKind::Ntlm)
    }

    pub fn needs_username(self) -> bool {
        self != AuthKind::Windows
    }

    /// The password is a short-lived token fetched for every connection.
    pub fn is_token(self) -> bool {
        matches!(self, AuthKind::AwsIam | AuthKind::EntraCli | AuthKind::EntraDevice | AuthKind::GoogleIam)
    }
}

/// Whether the connection must not fall back to plain TCP.
pub fn tls_required(profile: &ConnectionProfile) -> bool {
    profile.auth.is_token() || (profile.auth == AuthKind::Ldap && !profile.ssh.enabled)
}

/// Check the sign-in method of a networked profile.
pub fn validate(profile: &ConnectionProfile) -> Result<()> {
    let auth = profile.auth_kind();
    if auth == AuthKind::Password {
        return Ok(());
    }
    let label = auth.label(profile.engine);
    if !auth.available() {
        return Err(Error::invalid(format!("{label} is only available on Windows")));
    }
    if !methods(profile.engine).contains(&auth) {
        return Err(Error::invalid(format!("{} does not offer {label} sign-in", profile.engine.label())));
    }
    // Whoever answers gets the token or the password, so who answers must be
    // checked. On this computer there is no one in between, and an SSH tunnel
    // protects a password (a token always needs TLS).
    let reaches_server = auth.is_token() || (auth == AuthKind::Ldap && !profile.ssh.enabled);
    if reaches_server && !profile.on_this_computer() && !profile.ssl_mode.verifies() {
        let what = if auth.is_token() { "a token" } else { "your password" };
        return Err(Error::invalid(format!(
            "{label} sends {what} to the server, so its certificate must be checked: on the SSL page set Encryption to \"Verify CA\" \
             or \"Verify CA + host name\" (in a URL: ssl=verify_identity)"
        )));
    }
    if tls_required(profile) {
        if profile.ssl_mode == SslMode::Disabled {
            return Err(Error::invalid(format!("{label} needs encryption: choose a TLS mode on the SSL page")));
        }
        if !profile.socket.trim().is_empty() {
            return Err(Error::invalid(format!("{label} needs TLS and cannot use a local socket")));
        }
    }
    if auth == AuthKind::EntraDevice && profile.auth_options.entra_client.trim().is_empty() {
        return Err(Error::invalid("The device-code sign-in needs the application (client) ID of an app registration"));
    }
    Ok(())
}

/// What to send as the password of a new connection: the typed password, or a
/// fresh (cached) token. Kerberos and Windows sign-in send nothing.
pub async fn secret(profile: &ConnectionProfile, password: &str) -> Result<Zeroizing<String>> {
    match profile.auth {
        a if a.is_token() => crate::cloud::token(profile).await,
        a if a.uses_password() => Ok(Zeroizing::new(password.to_string())),
        AuthKind::Password | AuthKind::Ldap | AuthKind::Ntlm => unreachable!("they use a password"),
        _ => Ok(Zeroizing::new(String::new())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::SshConfig;

    #[test]
    fn every_engine_has_a_row_with_password_first() {
        for e in EngineKind::ALL {
            assert_eq!(methods(e)[0], AuthKind::Password, "{e:?}");
        }
        for (a, key) in AuthKind::KEYS {
            assert_eq!(AuthKind::from_key(key), Some(a));
            assert_eq!(serde_json::to_string(&a).unwrap(), format!("\"{key}\""));
        }
    }

    #[test]
    fn old_cleartext_switch_is_the_ldap_method() {
        let p: ConnectionProfile = serde_json::from_str(r#"{"cleartext_plugin":true}"#).unwrap();
        assert_eq!(p.auth_kind(), AuthKind::Ldap);
        assert!(p.validate().is_ok());
    }

    #[test]
    fn tokens_and_directory_passwords_need_a_checked_certificate() {
        for auth in [AuthKind::EntraCli, AuthKind::AwsIam, AuthKind::Ldap] {
            let mut p = ConnectionProfile { host: "db.example.com".into(), ..Default::default() };
            p.set_auth(auth);
            for mode in [SslMode::Preferred, SslMode::Required] {
                p.ssl_mode = mode;
                let e = p.validate().unwrap_err().to_string();
                assert!(e.contains("Verify CA"), "{auth:?} {mode:?}: {e}");
            }
            for mode in [SslMode::VerifyCa, SslMode::VerifyIdentity] {
                p.ssl_mode = mode;
                assert!(p.validate().is_ok(), "{auth:?} {mode:?}");
            }
            p.ssl_mode = SslMode::Preferred;
            p.host = "localhost".into();
            assert!(p.validate().is_ok(), "this computer");
            // Through a tunnel as connected: the driver sees 127.0.0.1.
            p.ssh = SshConfig { enabled: true, host: "h".into(), username: "u".into(), ..Default::default() };
            p.host = "127.0.0.1".into();
            p.via_tunnel = Some(("db.example.com".into(), 3306));
            assert_eq!(p.validate().is_ok(), auth == AuthKind::Ldap, "{auth:?}");
        }
        // The old switch without the method counts too.
        let p: ConnectionProfile = serde_json::from_str(r#"{"cleartext_plugin":true,"host":"db"}"#).unwrap();
        assert!(p.validate().is_err());
    }

    #[test]
    fn rules() {
        let mut p = ConnectionProfile { auth: AuthKind::AwsIam, ..Default::default() };
        assert!(p.validate().is_ok());
        assert!(!p.needs_password() && tls_required(&p));
        p.ssl_mode = SslMode::Disabled;
        assert!(p.validate().is_err(), "tokens need TLS");
        p.engine = EngineKind::SqlServer;
        p.ssl_mode = SslMode::Preferred;
        assert!(p.validate().is_err(), "not offered");
        let mut p = ConnectionProfile { auth: AuthKind::Ldap, ssl_mode: SslMode::Disabled, ..Default::default() };
        assert!(p.validate().is_err());
        p.ssh = SshConfig { enabled: true, host: "h".into(), username: "u".into(), ..Default::default() };
        assert!(p.validate().is_ok(), "the tunnel encrypts");
    }
}
