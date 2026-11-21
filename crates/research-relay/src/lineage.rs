use crate::{
    connect,
    source::{Pin, canonical, digest},
};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

type Setup = BTreeMap<String, Value>;
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS experiment_delta(id TEXT PRIMARY KEY,patch TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS experiment_revision(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT NOT NULL UNIQUE,
 parent TEXT REFERENCES experiment_revision(id),delta_id TEXT NOT NULL REFERENCES experiment_delta(id),setup_sha256 TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS experiment_revision_parent ON experiment_revision(parent,seq DESC);
CREATE INDEX IF NOT EXISTS experiment_revision_setup ON experiment_revision(setup_sha256,seq DESC);
CREATE TABLE IF NOT EXISTS experiment_pin(id INTEGER PRIMARY KEY,ref TEXT NOT NULL,sha256 TEXT NOT NULL,UNIQUE(ref,sha256));
CREATE TABLE IF NOT EXISTS experiment_result(id TEXT PRIMARY KEY,revision TEXT NOT NULL REFERENCES experiment_revision(id),verdict TEXT NOT NULL,metrics TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS experiment_result_revision ON experiment_result(revision);
CREATE TABLE IF NOT EXISTS experiment_result_pin(result_id TEXT NOT NULL REFERENCES experiment_result(id),
 pin_id INTEGER NOT NULL REFERENCES experiment_pin(id),ordinal INTEGER NOT NULL,PRIMARY KEY(result_id,ordinal),UNIQUE(result_id,pin_id));";

#[derive(Subcommand)]
pub(crate) enum Command {
    Commit {
        #[arg(long)]
        parent: Option<String>,
        #[arg(long, default_value = "{}")]
        set: String,
        #[arg(long)]
        unset: Vec<String>,
        #[arg(long)]
        requires: Vec<String>,
    },
    Checkout {
        revision: String,
    },
    Diff {
        revision: String,
        #[arg(long)]
        base: Option<String>,
    },
    Heads {
        #[arg(long, default_value_t=20, value_parser=clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    Log {
        head: String,
        #[arg(long, default_value_t=20, value_parser=clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    Record {
        revision: String,
        #[arg(long)]
        verdict: String,
        #[arg(long, default_value = "{}")]
        metrics: String,
        #[arg(long = "ref")]
        refs: Vec<String>,
    },
    Results {
        revision: String,
        #[arg(long, default_value_t=20, value_parser=clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    Rebase {
        #[arg(long)]
        base: String,
        #[arg(long)]
        tip: String,
        #[arg(long)]
        onto: String,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    set: Setup,
    unset: Vec<String>,
    requires: Vec<String>,
}

#[derive(Clone, Serialize)]
struct Revision {
    id: String,
    parent: Option<String>,
    setup_sha256: String,
    #[serde(flatten)]
    patch: Patch,
}

fn hash(value: Value) -> String {
    digest(canonical(&value).as_bytes())
}
fn config(value: &str) -> Result<Setup> {
    let input = if let Some(path) = value.strip_prefix('@') {
        std::fs::read_to_string(path)?
    } else {
        value.to_owned()
    };
    Ok(serde_json::from_str(&input)?)
}

fn get(db: &Connection, id: &str) -> Result<Revision> {
    let (parent, delta, setup_sha256, text): (Option<String>, String, String, String) = db.query_row(
        "SELECT r.parent,r.delta_id,r.setup_sha256,d.patch FROM experiment_revision r JOIN experiment_delta d ON d.id=r.delta_id WHERE r.id=?1",
        [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))
        .optional()?.with_context(|| format!("unknown experiment revision {id}"))?;
    let patch: Patch = serde_json::from_str(&text)?;
    ensure!(
        hash(json!(patch)) == delta && hash(json!({"parent":parent,"delta":delta})) == id,
        "corrupt experiment revision {id}"
    );
    Ok(Revision {
        id: id.into(),
        parent,
        setup_sha256,
        patch,
    })
}

fn apply(setup: &mut Setup, patch: &Patch, has_parent: bool) -> Result<()> {
    ensure!(
        patch
            .set
            .keys()
            .chain(&patch.unset)
            .chain(&patch.requires)
            .all(|key| !key.trim().is_empty()),
        "empty setting key"
    );
    ensure!(
        has_parent || (patch.unset.is_empty() && patch.requires.is_empty()),
        "root has parent-only operations"
    );
    for key in patch.unset.iter().chain(&patch.requires) {
        ensure!(setup.contains_key(key), "missing parent setting: {key}");
    }
    ensure!(
        !patch.unset.iter().any(|key| patch.set.contains_key(key)),
        "cannot set and remove a key"
    );
    for key in &patch.unset {
        setup.remove(key);
    }
    setup.extend(patch.set.clone());
    Ok(())
}

fn resolve(db: &Connection, id: &str) -> Result<Setup> {
    let mut cursor = Some(id.to_owned());
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    while let Some(id) = cursor {
        ensure!(seen.insert(id.clone()), "cycle in experiment ancestry");
        let revision = get(db, &id)?;
        cursor = revision.parent.clone();
        chain.push(revision);
    }
    let mut setup = Setup::new();
    for revision in chain.into_iter().rev() {
        apply(&mut setup, &revision.patch, revision.parent.is_some())?;
        ensure!(
            hash(json!(setup)) == revision.setup_sha256,
            "corrupt setup digest: {}",
            revision.id
        );
    }
    Ok(setup)
}

fn revision(parent: Option<String>, setup: &mut Setup, mut patch: Patch) -> Result<Revision> {
    for keys in [&mut patch.unset, &mut patch.requires] {
        keys.sort();
        ensure!(
            !keys.windows(2).any(|pair| pair[0] == pair[1]),
            "repeated setting key"
        );
    }
    apply(setup, &patch, parent.is_some())?;
    let delta = hash(json!(patch));
    let id = hash(json!({"parent":parent,"delta":delta}));
    Ok(Revision {
        id,
        parent,
        setup_sha256: hash(json!(setup)),
        patch,
    })
}

fn insert(db: &Connection, r: &Revision) -> Result<()> {
    let patch = canonical(&json!(r.patch));
    let delta = digest(patch.as_bytes());
    db.execute(
        "INSERT OR IGNORE INTO experiment_delta(id,patch) VALUES(?1,?2)",
        params![delta, patch],
    )?;
    db.execute("INSERT OR IGNORE INTO experiment_revision(id,parent,delta_id,setup_sha256) VALUES(?1,?2,?3,?4)",
        params![r.id,r.parent,delta,r.setup_sha256])?;
    let stored = get(db, &r.id)?;
    ensure!(
        canonical(&json!(stored)) == canonical(&json!(r)),
        "revision digest conflict"
    );
    Ok(())
}

fn same(left: &Setup, right: &Setup, key: &str) -> bool {
    left.get(key).map(canonical) == right.get(key).map(canonical)
}

fn state(setup: &Setup, key: &str) -> Value {
    setup
        .get(key)
        .map(|value| json!({"present":true,"value":value}))
        .unwrap_or_else(|| json!({"present":false}))
}

fn results(db: &Connection, root: &Path, setup: &str, limit: u32) -> Result<Vec<Value>> {
    let mut statement = db.prepare("SELECT o.id,o.revision,o.verdict,o.metrics FROM experiment_result o JOIN experiment_revision r ON o.revision=r.id WHERE r.setup_sha256=?1 ORDER BY r.seq DESC,o.id LIMIT ?2")?;
    let rows = statement.query_map(params![setup, limit], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    let mut outcome = Vec::new();
    for row in rows {
        let (id, revision, verdict, metrics) = row?;
        let mut statement = db.prepare("SELECT p.ref,p.sha256 FROM experiment_pin p JOIN experiment_result_pin rp ON p.id=rp.pin_id WHERE rp.result_id=?1 ORDER BY rp.ordinal")?;
        let pins = statement
            .query_map([&id], |r| {
                Ok(Pin {
                    locator: r.get(0)?,
                    sha256: r.get(1)?,
                    role: None,
                    focus: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let failures: Vec<_> = pins
            .iter()
            .filter_map(|pin| {
                pin.verify(root)
                    .err()
                    .map(|e| json!({"ref":pin.locator,"error":e.to_string()}))
            })
            .collect();
        outcome.push(json!({"id":id,"revision":revision,"verdict":verdict,"metrics":serde_json::from_str::<Value>(&metrics)?,"refs":pins,
            "evidence_state":if failures.is_empty(){"verified"}else{"stale"},"evidence_failures":failures}));
    }
    Ok(outcome)
}

fn rebase(
    db: &Connection,
    root: &Path,
    base: &str,
    tip: &str,
    onto: &str,
    write: bool,
) -> Result<Value> {
    let (mut old, mut new) = (resolve(db, base)?, resolve(db, onto)?);
    let mut current = get(db, onto)?;
    let mut chain = Vec::new();
    let mut cursor = tip.to_owned();
    let mut seen = BTreeSet::new();
    while cursor != base {
        ensure!(seen.insert(cursor.clone()), "cycle in experiment ancestry");
        let record = get(db, &cursor)?;
        cursor = record
            .parent
            .clone()
            .context("base must be an ancestor of tip")?;
        chain.push(record);
    }
    let mut blocked = false;
    let mut steps = Vec::new();
    let mut pending = Vec::new();
    for record in chain.into_iter().rev() {
        if blocked {
            steps.push(json!({"original":record.id,"status":"blocked"}));
            continue;
        }
        let mut expected = old.clone();
        apply(&mut expected, &record.patch, true)?;
        let keys: BTreeSet<_> = record
            .patch
            .set
            .keys()
            .chain(&record.patch.unset)
            .chain(&record.patch.requires)
            .collect();
        let mut conflicts = Vec::new();
        for key in keys {
            let guard = record.patch.requires.contains(key);
            if !same(&old, &new, key) && (guard || !same(&expected, &new, key)) {
                conflicts.push(json!({"key":key,"reason":if guard {"dependency_changed"} else {"edited_value_changed"},"expected":state(&old,key),"actual":state(&new,key)}));
            }
        }
        if !conflicts.is_empty() {
            blocked = true;
            steps.push(json!({"original":record.id,"status":"conflict","conflicts":conflicts}));
            continue;
        }
        let set = record
            .patch
            .set
            .into_iter()
            .filter(|(key, _)| !same(&expected, &new, key))
            .collect::<Setup>();
        let unset = record
            .patch
            .unset
            .into_iter()
            .filter(|key| new.contains_key(key))
            .collect::<Vec<_>>();
        if !set.is_empty() || !unset.is_empty() {
            current = revision(
                Some(current.id),
                &mut new,
                Patch {
                    set,
                    unset,
                    requires: record.patch.requires,
                },
            )?;
            pending.push(current.clone());
        }
        old = expected;
        let found = results(db, root, &current.setup_sha256, u32::MAX)?;
        let (valid, stale): (Vec<_>, Vec<_>) = found
            .iter()
            .partition(|r| r["evidence_state"] == "verified");
        let mut step = json!({"original":record.id,"revision":current.id,"status":if valid.is_empty(){"rerun"}else{"evidence_available"},"evidence":valid.iter().map(|r|&r["id"]).collect::<Vec<_>>()});
        if !stale.is_empty() {
            step["stale_evidence"] = json!(stale.iter().map(|r| &r["id"]).collect::<Vec<_>>());
        }
        steps.push(step);
    }
    if write && !blocked {
        for item in pending {
            insert(db, &item)?;
        }
    }
    Ok(
        json!({"base":base,"original_tip":tip,"onto":onto,"tip":if blocked{None}else{Some(current.id)},"applied":write&&!blocked,"steps":steps}),
    )
}

pub(crate) fn ensure_schema(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    Ok(())
}

pub(crate) fn execute(db: &mut Connection, root: &Path, command: Command) -> Result<Value> {
    let write = matches!(
        command,
        Command::Commit { .. } | Command::Record { .. } | Command::Rebase { apply: true, .. }
    );
    if write {
        ensure_schema(db)?;
    }
    let output = match command {
        Command::Commit {
            parent,
            set,
            unset,
            requires,
        } => {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut setup = parent
                .as_deref()
                .map(|id| resolve(&tx, id))
                .transpose()?
                .unwrap_or_default();
            let revision = revision(
                parent,
                &mut setup,
                Patch {
                    set: config(&set)?,
                    unset,
                    requires,
                },
            )?;
            insert(&tx, &revision)?;
            tx.commit()?;
            json!(revision)
        }
        Command::Checkout { revision } => {
            json!({"revision":get(&db,&revision)?,"setup":resolve(&db,&revision)?})
        }
        Command::Diff { revision, base } => {
            let record = get(&db, &revision)?;
            let base = base.or(record.parent.clone());
            if base == record.parent {
                json!({"from":base,"to":revision,"set":record.patch.set,"unset":record.patch.unset,"requires":record.patch.requires})
            } else {
                let before = base
                    .as_deref()
                    .map(|id| resolve(&db, id))
                    .transpose()?
                    .unwrap_or_default();
                let after = resolve(&db, &revision)?;
                json!({"from":base,"to":revision,"set":after.iter().filter(|(key,_)|!same(&before,&after,key)).collect::<BTreeMap<_,_>>(),"unset":before.keys().filter(|key|!after.contains_key(*key)).collect::<Vec<_>>()})
            }
        }
        Command::Heads { limit } => {
            let mut q=db.prepare("SELECT id,parent,setup_sha256 FROM experiment_revision r WHERE NOT EXISTS(SELECT 1 FROM experiment_revision c WHERE c.parent=r.id) ORDER BY seq DESC LIMIT ?1")?;
            let rows=q.query_map([limit],|r|Ok(json!({"id":r.get::<_,String>(0)?,"parent":r.get::<_,Option<String>>(1)?,"setup_sha256":r.get::<_,String>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
            json!({"heads":rows})
        }
        Command::Log { head, limit } => {
            let mut rows = Vec::new();
            let mut head = Some(head);
            while rows.len() < limit as usize {
                let Some(id) = head else { break };
                let r = get(&db, &id)?;
                head = r.parent.clone();
                rows.push(r);
            }
            json!({"revisions":rows,"next_head":head})
        }
        Command::Results { revision, limit } => {
            let setup_sha256 = get(db, &revision)?.setup_sha256;
            json!({
                "revision": revision,
                "setup_sha256": setup_sha256,
                "results": results(db, root, &setup_sha256, limit)?
            })
        }
        Command::Rebase {
            base,
            tip,
            onto,
            apply,
        } => {
            if apply {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let plan = rebase(&tx, root, &base, &tip, &onto, true)?;
                tx.commit()?;
                plan
            } else {
                rebase(&db, root, &base, &tip, &onto, false)?
            }
        }
        Command::Record {
            revision,
            verdict,
            metrics,
            refs,
        } => {
            ensure!(!verdict.trim().is_empty(), "verdict must have content");
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            get(&tx, &revision)?;
            let metrics = json!(config(&metrics)?);
            let mut pins = Vec::new();
            let mut seen = BTreeSet::new();
            for locator in refs {
                let pin = Pin::new(root, locator, None)?;
                if seen.insert((pin.locator.clone(), pin.sha256.clone())) {
                    pins.push(pin);
                }
            }
            let id =
                hash(json!({"revision":revision,"verdict":verdict,"metrics":metrics,"refs":pins}));
            tx.execute("INSERT OR IGNORE INTO experiment_result(id,revision,verdict,metrics) VALUES(?1,?2,?3,?4)",params![id,revision,verdict,canonical(&metrics)])?;
            let stored: (String, String, String) = tx.query_row(
                "SELECT revision,verdict,metrics FROM experiment_result WHERE id=?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            ensure!(
                stored == (revision.clone(), verdict.clone(), canonical(&metrics)),
                "result digest conflict"
            );
            for (ordinal, pin) in pins.iter().enumerate() {
                tx.execute(
                    "INSERT OR IGNORE INTO experiment_pin(ref,sha256) VALUES(?1,?2)",
                    params![pin.locator, pin.sha256],
                )?;
                tx.execute("INSERT OR IGNORE INTO experiment_result_pin(result_id,pin_id,ordinal) SELECT ?1,id,?2 FROM experiment_pin WHERE ref=?3 AND sha256=?4",params![id,ordinal,pin.locator,pin.sha256])?;
            }
            let stored=tx.prepare("SELECT p.ref,p.sha256 FROM experiment_pin p JOIN experiment_result_pin rp ON p.id=rp.pin_id WHERE rp.result_id=?1 ORDER BY rp.ordinal")?
                .query_map([&id],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(
                stored.iter().eq(pins
                    .iter()
                    .map(|p| (&p.locator, &p.sha256))
                    .map(|(a, b)| (a.clone(), b.clone()))
                    .collect::<Vec<_>>()
                    .iter()),
                "result evidence conflict"
            );
            tx.commit()?;
            json!({"id":id,"revision":revision,"verdict":verdict,"metrics":metrics,"refs":pins,"evidence_state":"verified","evidence_failures":[]})
        }
    };
    Ok(output)
}

pub(crate) fn run(path: &Path, root: &Path, command: Command) -> Result<()> {
    let write = matches!(
        command,
        Command::Commit { .. } | Command::Record { .. } | Command::Rebase { apply: true, .. }
    );
    let mut db = connect(path, write)?;
    let output = execute(&mut db, root, command)?;
    println!("{output}");
    Ok(())
}
