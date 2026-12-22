//! Users, roles, server status and running operations.

use mongodb::bson::{doc, Bson, Document};

use super::{json, MongoSession};
use crate::Result;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct RoleRef {
    pub role: String,
    pub db: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct User {
    pub name: String,
    pub db: String,
    pub roles: Vec<RoleRef>,
    pub mechanisms: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Operation {
    pub id: Bson,
    pub kind: String,
    pub namespace: String,
    pub seconds: i64,
    pub client: String,
    pub description: String,
    /// The command, as JSON.
    pub command: String,
}

/// Built-in roles that can be given per database.
pub const DATABASE_ROLES: [&str; 6] = ["read", "readWrite", "dbAdmin", "dbOwner", "userAdmin", "enableSharding"];
/// Built-in roles that only exist in `admin`.
pub const ADMIN_ROLES: [&str; 8] = [
    "readAnyDatabase",
    "readWriteAnyDatabase",
    "userAdminAnyDatabase",
    "dbAdminAnyDatabase",
    "clusterMonitor",
    "clusterAdmin",
    "backup",
    "root",
];

fn role_list(roles: &[RoleRef]) -> Vec<Bson> {
    roles.iter().map(|r| Bson::Document(doc! { "role": &r.role, "db": &r.db })).collect()
}

fn roles_of(d: &Document) -> Vec<RoleRef> {
    let list = d.get_array("roles").map(Vec::as_slice).unwrap_or_default();
    let role = |r: &Document| RoleRef { role: r.get_str("role").unwrap_or("").into(), db: r.get_str("db").unwrap_or("").into() };
    list.iter().filter_map(Bson::as_document).map(role).collect()
}

fn documents(reply: &Document, key: &str) -> Vec<Document> {
    reply.get_array(key).map(Vec::as_slice).unwrap_or_default().iter().filter_map(Bson::as_document).cloned().collect()
}

impl MongoSession {
    /// The users of every database.
    pub async fn users(&self) -> Result<Vec<User>> {
        let reply = self.command("admin", doc! { "usersInfo": { "forAllDBs": true } }).await?;
        let mut out: Vec<User> = documents(&reply, "users")
            .iter()
            .map(|u| User {
                name: u.get_str("user").unwrap_or("").into(),
                db: u.get_str("db").unwrap_or("").into(),
                roles: roles_of(u),
                mechanisms: u
                    .get_array("mechanisms")
                    .map(|m| m.iter().filter_map(Bson::as_str).map(str::to_string).collect())
                    .unwrap_or_default(),
            })
            .collect();
        out.sort_by(|a, b| (&a.db, &a.name).cmp(&(&b.db, &b.name)));
        Ok(out)
    }

    /// Roles that can be granted in `db`: built in and user defined.
    pub async fn roles(&self, db: &str) -> Result<Vec<String>> {
        let reply = self.command(db, doc! { "rolesInfo": 1, "showBuiltinRoles": true }).await?;
        let mut out: Vec<String> = documents(&reply, "roles").iter().filter_map(|r| r.get_str("role").ok().map(str::to_string)).collect();
        out.sort();
        Ok(out)
    }

    pub async fn create_user(&self, db: &str, name: &str, password: &str, roles: &[RoleRef]) -> Result<()> {
        self.writable()?;
        let mut c = doc! { "createUser": name, "roles": role_list(roles) };
        // Users of $external sign in with a certificate and have no password.
        if db != "$external" {
            c.insert("pwd", password);
        }
        self.command(db, c).await.map(drop)
    }

    /// Change the password, the roles, or both.
    pub async fn update_user(&self, db: &str, name: &str, password: Option<&str>, roles: Option<&[RoleRef]>) -> Result<()> {
        self.writable()?;
        let mut c = doc! { "updateUser": name };
        if let Some(p) = password {
            c.insert("pwd", p);
        }
        if let Some(r) = roles {
            c.insert("roles", role_list(r));
        }
        self.command(db, c).await.map(drop)
    }

    pub async fn drop_user(&self, db: &str, name: &str) -> Result<()> {
        self.writable()?;
        self.command(db, doc! { "dropUser": name }).await.map(drop)
    }

    pub async fn server_status(&self) -> Result<Document> {
        self.command("admin", doc! { "serverStatus": 1 }).await
    }

    /// The operations in progress.
    pub async fn operations(&self) -> Result<Vec<Operation>> {
        let reply = self.command("admin", doc! { "currentOp": 1, "$all": false }).await?;
        Ok(documents(&reply, "inprog")
            .iter()
            .map(|o| Operation {
                id: o.get("opid").cloned().unwrap_or(Bson::Null),
                kind: o.get_str("op").unwrap_or("").into(),
                namespace: o.get_str("ns").unwrap_or("").into(),
                seconds: o.get_i64("secs_running").or_else(|_| o.get_i32("secs_running").map(i64::from)).unwrap_or(0),
                client: o.get_str("client").or_else(|_| o.get_str("client_s")).unwrap_or("").into(),
                description: o.get_str("desc").unwrap_or("").into(),
                command: o.get_document("command").map(json::compact_document).unwrap_or_default(),
            })
            .collect())
    }

    pub async fn kill_operation(&self, id: &Bson) -> Result<()> {
        self.writable()?;
        self.command("admin", doc! { "killOp": 1, "op": id.clone() }).await.map(drop)
    }
}
