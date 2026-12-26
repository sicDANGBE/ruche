//! Utilisateur d'une image. Le contrôle et l'exécution passent par ici : s'ils
//! lisaient `USER` différemment, une image root pourrait entrer.

use crate::RootfsLayers;

/// Compte sous lequel tourne un programme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// Utilisateur.
    pub uid: u32,
    /// Groupe.
    pub gid: u32,
    /// Autres groupes.
    pub groups: Vec<u32>,
    /// Dossier personnel, s'il est absolu.
    pub home: Option<String>,
}

/// Résout `user[:group]` (noms ou nombres) avec `/etc/passwd` et `/etc/group`
/// de l'image, liens suivis sans jamais en sortir.
pub fn account(layers: &RootfsLayers, spec: &str) -> Result<Account, String> {
    let read = |file| {
        let b = layers.read(file).unwrap_or_default();
        String::from_utf8_lossy(&b).into_owned()
    };
    let (passwd, group) = (read("etc/passwd"), read("etc/group"));
    // Les lignes de moins de 4 champs sont mal formées : ignorées.
    let entry = |file: &str, key: usize, value: &str| -> Option<Vec<String>> {
        let mut lines = file.lines().map(|l| l.split(':').collect::<Vec<_>>());
        let f = lines.find(|f| f.len() >= 4 && f[key] == value)?;
        Some(f.into_iter().map(str::to_owned).collect())
    };
    let (user, wanted) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let (uid, line) = match user.parse::<u32>() {
        Ok(n) => (n, entry(&passwd, 2, &n.to_string())),
        Err(_) => {
            let absent = || format!("{user} absent de /etc/passwd");
            let f = entry(&passwd, 0, user).ok_or_else(absent)?;
            (f[2].parse().map_err(|_| "uid illisible")?, Some(f))
        }
    };
    let gid = match wanted {
        Some(g) => match g.parse() {
            Ok(n) => n,
            Err(_) => {
                let absent = || format!("groupe {g} absent de /etc/group");
                let f = entry(&group, 0, g).ok_or_else(absent)?;
                f[2].parse().map_err(|_| "gid illisible")?
            }
        },
        None => line.as_ref().and_then(|f| f[3].parse().ok()).unwrap_or(uid),
    };
    let member = |name: &String| -> Vec<u32> {
        let lines = group.lines().map(|l| l.split(':').collect::<Vec<_>>());
        lines
            .filter(|f| f.len() >= 4 && f[3].split(',').any(|m| m == name))
            .filter_map(|f| f[2].parse().ok())
            .filter(|g| *g != gid)
            .collect()
    };
    Ok(Account {
        uid,
        gid,
        groups: line.as_ref().map(|f| member(&f[0])).unwrap_or_default(),
        home: line.and_then(|f| f.get(5).filter(|h| h.starts_with('/')).cloned()),
    })
}
