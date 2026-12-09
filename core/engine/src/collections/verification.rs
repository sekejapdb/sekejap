//! Source-preserving verification of current typed rows and derived indexes.
use super::*;
use crate::pagewal::{CurrentReaderLimits, CurrentSourceReader};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueClass {
    Catalog,
    Primary,
    Derived,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueKind {
    Missing,
    Extra,
    Mismatch,
    Malformed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerificationIssue {
    pub class: IssueClass,
    pub kind: IssueKind,
    pub key: Vec<u8>,
    pub index: Option<IndexId>,
    pub entity: Option<EntityId>,
    pub message: String,
}

#[derive(Clone, Copy, Debug)]
pub struct VerificationLimits {
    pub source: CurrentReaderLimits,
    pub max_rows: u64,
    pub max_point_reads: u64,
    pub max_metadata: usize,
    pub max_issues: u64,
    pub preview: usize,
}
impl Default for VerificationLimits {
    fn default() -> Self {
        Self {
            source: CurrentReaderLimits::default(),
            max_rows: 10_000_000,
            max_point_reads: 50_000_000,
            max_metadata: 4096,
            max_issues: 1_000_000,
            preview: 64,
        }
    }
}

#[derive(Clone, Debug)]
pub struct VerificationReport {
    pub complete: bool,
    pub clean: bool,
    pub catalog_issues: u64,
    pub primary_issues: u64,
    pub derived_issues: u64,
    pub primary_rows: u64,
    pub derived_rows: u64,
    pub point_reads: u64,
    pub preview: Vec<VerificationIssue>,
    pub limitations: Vec<&'static str>,
}
impl Default for VerificationReport {
    fn default() -> Self {
        Self {
            complete: false,
            clean: false,
            catalog_issues: 0,
            primary_issues: 0,
            derived_issues: 0,
            primary_rows: 0,
            derived_rows: 0,
            point_reads: 0,
            preview: Vec::new(),
            limitations: Vec::new(),
        }
    }
}

struct Run<F> {
    reader: Arc<CurrentSourceReader>,
    limits: VerificationLimits,
    report: VerificationReport,
    emit: F,
    /// The Register of a Register file; `None` for a 0.18-format file.
    sup: Option<crate::supportive::header::Supportive>,
    /// Text index id -> is it in the runs form (`index::text::runs`)?
    text_runs: std::collections::BTreeMap<u64, bool>,
    /// Text index id (runs form) -> how many `(row, term)` pairs the rows
    /// hold, counted by the pass over the rows. The pass over the index
    /// checks each live posting against its row, so the two counts being
    /// equal means no posting is missing.
    text_expected: std::collections::BTreeMap<u64, u64>,
}
impl<F: FnMut(&VerificationIssue)> Run<F> {
    fn text_runs(&mut self, i: &IndexInfo) -> Result<bool> {
        if let Some(known) = self.text_runs.get(&i.id.0) {
            return Ok(*known);
        }
        let known = self
            .read(&crate::index::text::runs::pending_prefix(i.id))?
            .is_some();
        self.text_runs.insert(i.id.0, known);
        Ok(known)
    }
    /// A supportive value: the Register entry on a Register file, the 0.18
    /// primary-tree key otherwise. One budgeted point read either way.
    fn entry(&mut self, key: &crate::supportive::carrier::Key, legacy: &[u8]) -> Result<Option<Vec<u8>>> {
        match self.sup.clone() {
            Some(sup) => {
                self.read(&[])?;
                Ok(sup.register.get(&*self.reader, key)?.map(|(_, p)| p))
            }
            None => self.read(legacy),
        }
    }
    /// A layout by id, from either format.
    fn layout(&mut self, id: u32) -> Result<Layout> {
        match self.sup.clone() {
            Some(sup) => {
                self.read(&[])?;
                Ok(super::register_catalog::read_layout(&*self.reader, &sup, id, None)?
                    .ok_or_else(|| corrupt("layout missing"))?
                    .1)
            }
            None => layout(|k| self.read(k), id),
        }
    }
    /// A catalog record by id, from either format.
    fn catalog(&mut self, id: CollectionId) -> Result<Catalog> {
        match self.sup.clone() {
            Some(sup) => {
                self.read(&[])?;
                super::register_catalog::read_catalog(&*self.reader, &sup, id)?
                    .ok_or_else(|| corrupt("collection descriptor missing"))
            }
            None => replicas(|k| self.read(k), |copy| replica_key(1, id.0, copy), parse_catalog),
        }
    }
    fn issue(&mut self, issue: VerificationIssue) -> Result<()> {
        let total =
            self.report.catalog_issues + self.report.primary_issues + self.report.derived_issues;
        if total >= self.limits.max_issues {
            return Err(Error::Kernel(kernel::Error::ResourceLimit(
                "index verifier issue budget exceeded",
            )));
        }
        match issue.class {
            IssueClass::Catalog => self.report.catalog_issues += 1,
            IssueClass::Primary => self.report.primary_issues += 1,
            IssueClass::Derived => self.report.derived_issues += 1,
        }
        if self.report.preview.len() < self.limits.preview {
            self.report.preview.push(issue.clone());
        }
        (self.emit)(&issue);
        Ok(())
    }
    fn read(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.report.point_reads = self
            .report
            .point_reads
            .checked_add(1)
            .ok_or_else(|| corrupt("verifier read count"))?;
        if self.report.point_reads > self.limits.max_point_reads {
            return Err(Error::Kernel(kernel::Error::ResourceLimit(
                "index verifier point-read budget exceeded",
            )));
        }
        self.reader.get(key).map_err(Error::from)
    }
    /// The same budgeted point read, in the tree that actually holds this
    /// index's entries. A version-1 index is the primary tree, unchanged.
    fn read_index(&mut self, i: &IndexInfo, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(t) = i.tree else { return self.read(key) };
        self.report.point_reads = self
            .report
            .point_reads
            .checked_add(1)
            .ok_or_else(|| corrupt("verifier read count"))?;
        if self.report.point_reads > self.limits.max_point_reads {
            return Err(Error::Kernel(kernel::Error::ResourceLimit(
                "index verifier point-read budget exceeded",
            )));
        }
        self.reader.get_in(t.id, t.root, key).map_err(Error::from)
    }
    fn row(&mut self, derived: bool) -> Result<()> {
        let n = if derived {
            &mut self.report.derived_rows
        } else {
            &mut self.report.primary_rows
        };
        *n = n
            .checked_add(1)
            .ok_or_else(|| corrupt("verifier row count"))?;
        if *n > self.limits.max_rows {
            return Err(Error::Kernel(kernel::Error::ResourceLimit(
                "index verifier row budget exceeded",
            )));
        }
        Ok(())
    }
    fn mismatch(
        &mut self,
        class: IssueClass,
        key: &[u8],
        index: Option<IndexId>,
        entity: Option<EntityId>,
        actual: Option<&[u8]>,
        expected: Option<&[u8]>,
        message: &str,
    ) -> Result<()> {
        if actual == expected {
            return Ok(());
        }
        let kind = match (actual, expected) {
            (None, Some(_)) => IssueKind::Missing,
            (Some(_), None) => IssueKind::Extra,
            _ => IssueKind::Mismatch,
        };
        self.issue(VerificationIssue {
            class,
            kind,
            key: key.to_vec(),
            index,
            entity,
            message: message.into(),
        })
    }
}

fn tag_end(tag: u8) -> Vec<u8> {
    vec![tag.saturating_add(1)]
}
fn visit(
    reader: &CurrentSourceReader,
    start: &[u8],
    end: Option<&[u8]>,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<u64> {
    let mut detail = None;
    let raw = reader.visit_range(start, end, |k, v| match f(k, v) {
        Ok(()) => Ok(()),
        Err(e) => {
            detail = Some(e);
            Err(kernel::Error::Corrupt {
                page_no: 0,
                why: "typed verifier callback refused",
            })
        }
    });
    if let Some(e) = detail {
        return Err(e);
    }
    raw.map_err(Error::from)
}
/// Walk one index's entries wherever they live. Every page of a per-index
/// tree must carry that index's tree id, so a descriptor root pointing at a
/// page of another tree -- or at a free page -- is refused here, which is the
/// check that makes a wrong root visible instead of silently empty.
fn visit_index(
    reader: &CurrentSourceReader,
    i: &IndexInfo,
    start: &[u8],
    end: Option<&[u8]>,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<u64> {
    let Some(t) = i.tree else { return visit(reader, start, end, f) };
    let mut detail = None;
    let raw = reader.visit_tree_range(t.id, t.root, start, end, |k, v| match f(k, v) {
        Ok(()) => Ok(()),
        Err(e) => {
            detail = Some(e);
            Err(kernel::Error::Corrupt {
                page_no: 0,
                why: "typed verifier callback refused",
            })
        }
    });
    if let Some(e) = detail {
        return Err(e);
    }
    raw.map_err(Error::from)
}
fn visit_all(
    reader: &CurrentSourceReader,
    f: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<u64> {
    visit(reader, &[], None, f)
}
fn decode_layout(bytes: &[u8]) -> Result<Layout> {
    match Layout::from_descriptor(bytes) {
        Ok(layout) => Ok(layout),
        Err(error) => {
            let message = error.to_string();
            if (bytes.len() == 2081
                && bytes.starts_with(b"E4")
                && !bytes.starts_with(b"E4P0LAY\0")
                && crc32c::crc32c(&bytes[..2077])
                    == u32::from_le_bytes(bytes[2077..].try_into().unwrap()))
                || message.contains("unknown layout type")
            {
                Err(Error::Unsupported(format!(
                    "layout descriptor version/type: {message}"
                )))
            } else {
                Err(corrupt(message))
            }
        }
    }
}
fn layout<R: FnMut(&[u8]) -> Result<Option<Vec<u8>>>>(get: R, id: u32) -> Result<Layout> {
    replicas(get, |copy| layout_key(id, copy), decode_layout)
}
fn sequence(bytes: &[u8]) -> Result<u64> {
    let body = unpack(bytes, COUNTER_MAGIC)?;
    if body.len() != 8 {
        return Err(corrupt("sequence counter length"));
    }
    let next = u64::from_be_bytes(body.try_into().unwrap());
    if next == 0 {
        return Err(corrupt("zero sequence counter"));
    }
    Ok(next)
}
fn field(layout: &Layout, row: &[u8], name: &str) -> Result<crate::dense_v3::FieldValue> {
    crate::dense_v3::read_field(layout, row, name).map_err(corrupt)
}
fn malformed<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    class: IssueClass,
    key: &[u8],
    index: Option<IndexId>,
    entity: Option<EntityId>,
    message: &str,
) -> Result<()> {
    run.issue(VerificationIssue {
        class,
        kind: IssueKind::Malformed,
        key: key.to_vec(),
        index,
        entity,
        message: message.into(),
    })
}
fn verify_collections<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    header: HeaderInfo,
) -> Result<Vec<(Catalog, u64)>> {
    if run.sup.is_some() {
        return verify_collections_register(run, header);
    }
    let mut catalogs: Vec<(Catalog, u64)> = Vec::new();
    let source = run.reader.clone();
    visit(&source, &[1], Some(&[2]), |key, value| {
        run.row(true)?;
        if key.len() < 3 || key[1] > 2 {
            return Err(corrupt("collection descriptor replica key"));
        }
        let mut at = 2;
        let raw = read_ordered(key, &mut at)?;
        let id = CollectionId(u32::try_from(raw).map_err(corrupt)?);
        if at != key.len() || id.0 == 0 || id.0 >= header.next_collection {
            return Err(corrupt("collection descriptor identity"));
        }
        match parse_catalog(value) {
            Ok(decoded) if decoded.id == id => {}
            Ok(_) => return Err(corrupt("collection descriptor key/value identity")),
            Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
            Err(_) => run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Malformed,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "collection descriptor replica damaged".into(),
            })?,
        }
        if catalogs.iter().any(|entry| entry.0.id == id) {
            return Ok(());
        }
        if catalogs.len() == run.limits.max_metadata {
            return Err(Error::Kernel(kernel::Error::ResourceLimit(
                "index verifier metadata budget exceeded",
            )));
        }
        let canonical = replicas(
            |k| run.read(k),
            |copy| replica_key(1, id.0, copy),
            parse_catalog,
        )?;
        for copy in 0..3u8 {
            let replica = replica_key(1, id.0, copy);
            match run.read(&replica)? {
                None => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key: replica,
                    index: None,
                    entity: None,
                    message: "collection descriptor replica missing".into(),
                })?,
                Some(bytes) if parse_catalog(&bytes).ok().as_ref() == Some(&canonical) => {}
                Some(bytes) => match parse_catalog(&bytes) {
                    Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                    _ => run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key: replica,
                        index: None,
                        entity: None,
                        message: "collection descriptor replica damaged/conflicting".into(),
                    })?,
                },
            }
        }
        let name = name_key_in(canonical.schema.as_deref(), &canonical.name);
        let actual = run.read(&name)?;
        run.mismatch(
            IssueClass::Catalog,
            &name,
            None,
            None,
            actual.as_deref(),
            Some(&canonical.id.0.to_be_bytes()),
            "collection-name mapping",
        )?;
        let current = layout(|k| run.read(k), canonical.layout)?;
        if current.id != u64::from(canonical.layout) || canonical.layout >= header.next_layout {
            return Err(corrupt("collection current layout identity"));
        }
        let counter = replicas(|k| run.read(k), |copy| replica_key(2, id.0, copy), sequence)?;
        for copy in 0..3u8 {
            let key = replica_key(2, id.0, copy);
            match run.read(&key)? {
                None => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key,
                    index: None,
                    entity: None,
                    message: "sequence counter replica missing".into(),
                })?,
                Some(bytes) if sequence(&bytes).ok() == Some(counter) => {}
                Some(_) => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Malformed,
                    key,
                    index: None,
                    entity: None,
                    message: "sequence counter replica damaged/conflicting".into(),
                })?,
            }
        }
        catalogs.push((canonical, counter));
        Ok(())
    })?;
    let source = run.reader.clone();
    let schemas_admitted = header
        .indexes
        .is_some_and(|h| h.features & SCHEMA_FEATURE != 0);
    let mut schemas: Vec<String> = Vec::new();
    visit(&source, &[0x10], Some(&[0x11]), |key, value| {
        run.row(true)?;
        let (schema, name) = match parse_name_key(key)? {
            NameEntry::Schema(schema) => {
                if !schemas_admitted {
                    return Err(corrupt("schema record without feature admission"));
                }
                if !value.is_empty() {
                    run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key: key.to_vec(),
                        index: None,
                        entity: None,
                        message: "schema record value".into(),
                    })?;
                }
                schemas.push(schema.to_owned());
                return Ok(());
            }
            NameEntry::Table { schema, name } => (schema, name),
        };
        if schema.is_some() && !schemas.iter().any(|s| Some(s.as_str()) == schema) {
            // The schema's own record sorts before its tables, so a table
            // met first names a schema with no record.
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Missing,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "collection-name mapping in a schema with no record".into(),
            })?;
        }
        if value.len() != 4 {
            return Err(corrupt("collection-name mapping value"));
        }
        let id = CollectionId(u32::from_be_bytes(value.try_into().unwrap()));
        if !catalogs
            .iter()
            .any(|(c, _)| c.id == id && c.name == name && c.schema.as_deref() == schema)
        {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "orphan collection-name mapping".into(),
            })?;
        }
        Ok(())
    })?;
    let source = run.reader.clone();
    visit(&source, &[2], Some(&[3]), |key, value| {
        run.row(true)?;
        if key.len() < 3 || key[1] > 2 {
            return Err(corrupt("sequence counter replica key"));
        }
        let mut at = 2;
        let id = CollectionId(u32::try_from(read_ordered(key, &mut at)?).map_err(corrupt)?);
        if at != key.len() || id.0 == 0 {
            return Err(corrupt("sequence counter identity"));
        }
        if sequence(value).is_err() {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Malformed,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "sequence counter replica damaged".into(),
            })?;
            return Ok(());
        }
        if id.0 >= header.next_collection || !catalogs.iter().any(|(catalog, _)| catalog.id == id) {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "orphan sequence counter replica".into(),
            })?;
        }
        Ok(())
    })?;
    let expected_collections = usize::try_from(header.next_collection - 1)
        .map_err(|_| corrupt("collection allocator domain"))?;
    if expected_collections > run.limits.max_metadata {
        return Err(Error::Kernel(kernel::Error::ResourceLimit(
            "index verifier collection metadata budget exceeded",
        )));
    }
    if catalogs.len() != expected_collections {
        run.issue(VerificationIssue {
            class: IssueClass::Catalog,
            kind: IssueKind::Missing,
            key: vec![1],
            index: None,
            entity: None,
            message: "collection allocator has missing descriptor identities".into(),
        })?;
    }
    verify_layouts(run, header)?;
    Ok(catalogs)
}

/// [`verify_collections`] on a Register file: every table the allocator
/// names is read through the Register's damage rules, its name must resolve
/// back to it and its layout must be readable. Register damage itself is the
/// Register verifier's (`crate::supportive::verify`).
fn verify_collections_register<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    header: HeaderInfo,
) -> Result<Vec<(Catalog, u64)>> {
    use crate::supportive::schema::{NAME_SCHEMA, NAME_TABLE};
    let sup = run.sup.clone().expect("a Register file");
    let expected = usize::try_from(header.next_collection - 1)
        .map_err(|_| corrupt("collection allocator domain"))?;
    if expected > run.limits.max_metadata {
        return Err(Error::Kernel(kernel::Error::ResourceLimit(
            "index verifier collection metadata budget exceeded",
        )));
    }
    let mut catalogs = Vec::new();
    for id in 1..header.next_collection {
        run.row(true)?;
        let reader = run.reader.clone();
        let Some(c) = super::register_catalog::read_catalog(&*reader, &sup, CollectionId(id))? else {
            continue;
        };
        let schema = super::register_catalog::schema_id(&*reader, &sup, c.schema.as_deref())?;
        let named = match schema {
            Some(schema) => super::register_catalog::table_id(&*reader, &sup, schema, &c.name)?,
            None => None,
        };
        if named != Some(id) {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Missing,
                key: vec![],
                index: None,
                entity: None,
                message: format!("table {id}: its name does not resolve to it"),
            })?;
        }
        if c.layout >= header.next_layout {
            return Err(corrupt("collection current layout identity"));
        }
        run.layout(c.layout)?;
        let counter = super::register_catalog::sequence(&*reader, &sup, id)?;
        catalogs.push((c, counter));
    }
    let reader = run.reader.clone();
    let mut owners = vec![0u64];
    owners.extend(super::register_catalog::names(&*reader, &sup, NAME_SCHEMA, 0)?.into_iter().map(|(_, id)| id));
    for schema in owners {
        for (name, id) in super::register_catalog::names(&*reader, &sup, NAME_TABLE, schema)? {
            run.row(true)?;
            if !catalogs.iter().any(|(c, _)| u64::from(c.id.0) == id && c.name == name) {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Extra,
                    key: vec![],
                    index: None,
                    entity: None,
                    message: format!("orphan table name `{name}`"),
                })?;
            }
        }
    }
    Ok(catalogs)
}

fn verify_layouts<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    header: HeaderInfo,
) -> Result<()> {
    let expected =
        usize::try_from(header.next_layout - 1).map_err(|_| corrupt("layout allocator domain"))?;
    if expected > run.limits.max_metadata {
        return Err(Error::Kernel(kernel::Error::ResourceLimit(
            "index verifier layout metadata budget exceeded",
        )));
    }
    let source = run.reader.clone();
    visit(&source, &[0, 240], Some(&[0, 241]), |key, value| {
        run.row(true)?;
        if key.len() != 10 {
            return Err(corrupt("layout descriptor replica key"));
        }
        let slot = u64::from_be_bytes(key[2..].try_into().unwrap());
        let id = slot / 3;
        if id == 0 {
            return Err(corrupt("layout descriptor slot identity"));
        }
        let decoded = match decode_layout(value) {
            Ok(decoded) => decoded,
            Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
            Err(_) => {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Malformed,
                    key: key.to_vec(),
                    index: None,
                    entity: None,
                    message: "layout descriptor replica damaged".into(),
                })?;
                return Ok(());
            }
        };
        if decoded.id != id {
            return Err(corrupt("layout descriptor key/value identity"));
        }
        if id >= u64::from(header.next_layout) {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "layout descriptor identity exceeds preserved allocator".into(),
            })?;
        }
        Ok(())
    })?;
    for id in 1..header.next_layout {
        let mut canonical = None;
        for copy in 0..3u8 {
            let key = layout_key(id, copy);
            let Some(bytes) = run.read(&key)? else {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key,
                    index: None,
                    entity: None,
                    message: "layout descriptor replica missing".into(),
                })?;
                continue;
            };
            match decode_layout(&bytes) {
                Ok(candidate) if candidate.id == u64::from(id) => {
                    if let Some(old) = &canonical {
                        if old != &candidate {
                            return Err(corrupt("conflicting layout descriptor replicas"));
                        }
                    } else {
                        canonical = Some(candidate);
                    }
                }
                Ok(_) => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Mismatch,
                    key,
                    index: None,
                    entity: None,
                    message: "layout descriptor key/value identity mismatch".into(),
                })?,
                Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                Err(_) => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Malformed,
                    key,
                    index: None,
                    entity: None,
                    message: "layout descriptor replica damaged".into(),
                })?,
            }
        }
        if canonical.is_none() {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Missing,
                key: layout_key(id, 0),
                index: None,
                entity: None,
                message: "layout allocator identity has no usable descriptor replica".into(),
            })?;
        }
    }
    Ok(())
}
/// Verify the newest committed source without opening a writer or ordinary
/// snapshot. Issues stream to `emit`; only the bounded preview is retained.
/// Every live row-count record against the INDEPENDENT tally of the primary
/// keyspace this pass just walked.
///
/// Three findings, all `Corrupt` class and all named:
///
/// * a record whose number is not the walk's -- the one the feature exists to
///   make impossible, because the record and the rows it counts ride the same
///   transaction;
/// * a record for a collection the catalog does not hold, which is a key the
///   collection drop should have removed;
/// * a record in a file whose header does not declare
///   [`row_count::ROW_COUNT_FEATURE`], which would be a keyspace an older
///   binary is not told about.
///
/// A collection with NO record is not a finding. A database written before
/// the feature has none, and a backfill is allowed to be half done: what is
/// forbidden is a record that lies, not the absence of one.
fn verify_row_counts<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    catalogs: &[(Catalog, u64)],
    live_rows: &BTreeMap<CollectionId, u64>,
    ih: Option<IndexHeader>,
) -> Result<()> {
    let declared = ih.is_some_and(|h| h.features & row_count::ROW_COUNT_FEATURE != 0);
    let source = run.reader.clone();
    let mut found: BTreeMap<CollectionId, u64> = BTreeMap::new();
    if run.sup.is_some() {
        for (catalog, _) in catalogs {
            let key = crate::supportive::schema::row_count_key(u64::from(catalog.id.0));
            if let Some(bytes) = run.entry(&key, &[])? {
                match row_count::decode(&bytes) {
                    Ok(record) => {
                        found.insert(catalog.id, record.rows);
                    }
                    // Ignorable: a damaged record is rebuilt, not a refusal.
                    Err(_) => {}
                }
            }
        }
    }
    visit(
        &source,
        &[row_count::ROW_COUNT],
        Some(&[row_count::ROW_COUNT + 1]),
        |key, value| {
            run.row(true)?;
            let mut at = 1;
            let raw = read_ordered(key, &mut at)?;
            let id = CollectionId(u32::try_from(raw).map_err(corrupt)?);
            if at != key.len() || id.0 == 0 {
                return Err(corrupt("live row count record key"));
            }
            if !declared {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Extra,
                    key: key.to_vec(),
                    index: None,
                    entity: None,
                    message: "live row count record in a file that does not declare the feature"
                        .into(),
                })?;
                return Ok(());
            }
            let record = match row_count::decode(value) {
                Ok(record) => record,
                Err(_) => {
                    run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key: key.to_vec(),
                        index: None,
                        entity: None,
                        message: "live row count record is malformed".into(),
                    })?;
                    return Ok(());
                }
            };
            found.insert(id, record.rows);
            Ok(())
        },
    )?;
    for (id, rows) in &found {
        let Some((catalog, _)) = catalogs.iter().find(|(c, _)| c.id == *id) else {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Extra,
                key: row_count::row_count_key(*id),
                index: None,
                entity: None,
                message: "live row count record for a collection the catalog does not hold".into(),
            })?;
            continue;
        };
        // A DROPPING collection is mid-drop: its rows are being removed in
        // committed steps and its record goes in the last one, so a number
        // that is ahead of the surviving rows is the drop working, not damage.
        if catalog.drop.is_some() {
            continue;
        }
        let walked = live_rows.get(id).copied().unwrap_or(0);
        if *rows != walked {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Mismatch,
                key: row_count::row_count_key(*id),
                index: None,
                entity: None,
                message: format!(
                    "live row count record says {rows} row(s); an independent walk of `{}` found {walked}",
                    catalog.name
                ),
            })?;
        }
    }
    Ok(())
}

pub fn verify_indexed_source(
    path: impl AsRef<Path>,
    limits: VerificationLimits,
    emit: impl FnMut(&VerificationIssue),
) -> Result<VerificationReport> {
    if limits.max_rows == 0 || limits.max_point_reads == 0 || limits.max_metadata == 0 {
        return Err(invalid("index verifier limits must be nonzero"));
    }
    let reader =
        Arc::new(CurrentSourceReader::open(path.as_ref(), limits.source).map_err(Error::from)?);
    let mut run = Run {
        reader,
        limits,
        report: VerificationReport::default(),
        emit,
        sup: None,
        text_runs: Default::default(),
        text_expected: Default::default(),
    };
    let header = if crate::supportive::header::anchored(&*run.reader)? {
        // A Register file: the header facts are Register entries, read by
        // the Register's own damage rules.
        let sup = crate::supportive::header::Supportive::read(&*run.reader)?;
        let count = super::register_catalog::index_ids(&*run.reader, &sup)?.len();
        let h = super::header_of(&sup, u32::try_from(count).map_err(corrupt)?)?;
        run.sup = Some(sup);
        h
    } else {
        let header = replicas(|k| run.read(k), |copy| vec![0, 0, copy], parse_header)?;
        for copy in 0..3u8 {
            let key = vec![0, 0, copy];
            match run.read(&key)? {
                None => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key,
                    index: None,
                    entity: None,
                    message: "typed header replica missing".into(),
                })?,
                Some(bytes) => match parse_header(&bytes) {
                    Ok(candidate) if candidate == header => {}
                    Ok(_) => return Err(corrupt("conflicting typed header replicas")),
                    Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                    Err(_) => run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key,
                        index: None,
                        entity: None,
                        message: "typed header replica damaged".into(),
                    })?,
                },
            }
        }
        header
    };
    let ih = header.indexes;
    let catalogs = verify_collections(&mut run, header)?;
    let mut indexes = Vec::new();
    let source = run.reader.clone();
    if let Some(sup) = run.sup.clone() {
        for id in super::register_catalog::index_ids(&*source, &sup)? {
            run.row(true)?;
            if ih.is_some_and(|h| id.0 >= h.next) {
                return Err(corrupt("verifier index registry"));
            }
            let info = super::register_catalog::read_index(&*source, &sup, id)?
                .ok_or_else(|| corrupt("verifier index registry"))?;
            if super::register_catalog::index_id(&*source, &sup, info.collection, &info.name)? != Some(id) {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key: vec![],
                    index: Some(id),
                    entity: None,
                    message: "index-name mapping".into(),
                })?;
            }
            indexes.push(info);
        }
    }
    visit(
        &source,
        &[catalog::REGISTRY],
        Some(&tag_end(catalog::REGISTRY)),
        |key, value| {
            run.row(true)?;
            let mut at = 1;
            let id = IndexId(read_ordered(key, &mut at)?);
            if at != key.len()
                || id.0 == 0
                || value.len() != 4
                || ih.is_some_and(|h| id.0 >= h.next)
            {
                return Err(corrupt("verifier index registry"));
            }
            let info = catalog::read_index(|k| run.read(k), id)?;
            if value != info.collection.0.to_be_bytes() {
                return Err(corrupt("verifier registry collection"));
            }
            if indexes.len() == run.limits.max_metadata {
                return Err(Error::Kernel(kernel::Error::ResourceLimit(
                    "index verifier metadata budget exceeded",
                )));
            }
            indexes.push(info);
            Ok(())
        },
    )?;
    if indexes.len() != ih.map_or(0, |h| h.count as usize) {
        run.issue(VerificationIssue {
            class: IssueClass::Catalog,
            kind: IssueKind::Mismatch,
            key: vec![catalog::REGISTRY],
            index: None,
            entity: None,
            message: "index header count disagrees with registry".into(),
        })?;
    }
    if catalogs.is_empty() && header.next_collection != 1 {
        run.issue(VerificationIssue {
            class: IssueClass::Catalog,
            kind: IssueKind::Mismatch,
            key: vec![1],
            index: None,
            entity: None,
            message: "collection allocator has no corresponding descriptors".into(),
        })?;
    }
    let source = run.reader.clone();
    visit(
        &source,
        &[catalog::DESCRIPTOR],
        Some(&tag_end(catalog::DESCRIPTOR)),
        |key, value| {
            run.row(true)?;
            if key.len() < 3 || key[1] > 2 {
                return Err(corrupt("index descriptor replica key"));
            }
            let mut at = 2;
            let id = IndexId(read_ordered(key, &mut at)?);
            if at != key.len() || id.0 == 0 {
                return Err(corrupt("index descriptor replica identity"));
            }
            if ih.is_some_and(|header| id.0 >= header.next) {
                return Err(corrupt("index descriptor identity exceeds allocator"));
            }
            let decoded = match catalog::decode(value) {
                Ok(decoded) => decoded,
                Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                Err(_) => {
                    run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key: key.to_vec(),
                        index: Some(id),
                        entity: None,
                        message: "index descriptor replica damaged".into(),
                    })?;
                    return Ok(());
                }
            };
            if decoded.id != id {
                return Err(corrupt("index descriptor key/value identity"));
            }
            let registry = catalog::ikey(catalog::REGISTRY, id);
            if run.read(&registry)?.is_none() {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Extra,
                    key: key.to_vec(),
                    index: Some(id),
                    entity: None,
                    message: "orphan index descriptor replica".into(),
                })?;
            }
            if let Some(header) = ih {
                let required = match decoded.family {
                    IndexFamily::Scalar => 1,
                    IndexFamily::ExactVector => crate::index::vector::exact::VECTOR_FEATURE,
                    IndexFamily::QuantizedVector => {
                        crate::index::vector::quantized::QUANTIZED_VECTOR_FEATURE
                    }
                    IndexFamily::SpatialPoint => crate::index::spatial::point::SPATIAL_FEATURE,
                    IndexFamily::SpatialGeometry => crate::index::spatial::geometry_index::GEOMETRY_FEATURE,
                    IndexFamily::Text => crate::index::text::TEXT_FEATURE,
                    IndexFamily::VamanaGraph => crate::index::vector::graph::VAMANA_FEATURE,
                } | if decoded.analyzer == Some(crate::collections::TextAnalyzer::Trigram) {
                    crate::index::text::TRIGRAM_FEATURE
                } else {
                    0
                };
                if header.features & required != required {
                    return Err(corrupt("index descriptor lacks required feature bit"));
                }
            }
            Ok(())
        },
    )?;
    let legacy = run.sup.is_none();
    for info in indexes.iter().filter(|_| legacy) {
        for copy in 0..3u8 {
            let key = catalog::dkey(info.id, copy);
            match run.read(&key)? {
                None => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key,
                    index: Some(info.id),
                    entity: None,
                    message: "index descriptor replica missing".into(),
                })?,
                Some(bytes) => match catalog::decode(&bytes) {
                    Ok(candidate) if candidate == *info => {}
                    Ok(_) => return Err(corrupt("conflicting index descriptor replicas")),
                    Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                    Err(_) => run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key,
                        index: Some(info.id),
                        entity: None,
                        message: "index descriptor replica damaged".into(),
                    })?,
                },
            }
        }
        let mapped = run.read(&catalog::ckey(info.collection, info.id))?;
        run.mismatch(
            IssueClass::Catalog,
            &catalog::ckey(info.collection, info.id),
            Some(info.id),
            None,
            mapped.as_deref(),
            Some(&[]),
            "collection-index mapping",
        )?;
        let want = ordered(info.id.0);
        let named = run.read(&catalog::nkey(info.collection, &info.name))?;
        run.mismatch(
            IssueClass::Catalog,
            &catalog::nkey(info.collection, &info.name),
            Some(info.id),
            None,
            named.as_deref(),
            Some(&want),
            "index-name mapping",
        )?;
        let c = run.catalog(info.collection)?;
        let l = run.layout(c.layout)?;
        // The SOURCE kind, which is `info.kind` for an ordinary index and the
        // expression's input kind for an expression one: `col->>'m'` reads a
        // `Json` column and stores `Text`.
        let source = info.source_kind();
        if !l
            .fields
            .iter()
            .any(|(n, k)| n == &info.field && k == &source)
        {
            return Err(corrupt("indexed field/layout mismatch"));
        }
    }
    if run.sup.is_some() {
        for info in &indexes {
            let c = run.catalog(info.collection)?;
            let l = run.layout(c.layout)?;
            let source = info.source_kind();
            if !l.fields.iter().any(|(n, k)| n == &info.field && k == &source) {
                return Err(corrupt("indexed field/layout mismatch"));
            }
        }
    } else {
        verify_index_mappings(&mut run, &indexes)?;
    }
    for info in &indexes {
        if info.state != IndexState::Ready {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Mismatch,
                key: catalog::dkey(info.id, 0),
                index: Some(info.id),
                entity: None,
                message:
                    "BUILDING/DROPPING index is not eligible for complete derived verification"
                        .into(),
            })?;
        }
    }
    // Intact unknown key tags cannot be silently copied by a typed verifier.
    let source = run.reader.clone();
    visit_all(&source, |key, _| {
        run.row(true)?;
        let known = matches!(
            key.first(),
            Some(
                0 | 1
                    | 2
                    | 3
                    | 4
                    | 5
                    | 6
                    | 7
                    | 8
                    | 9
                    | 0x10
                    | 0x11
                    | 0x12
                    | 0x20
                    | 0x40
                    | 0x60
                    | 0x70
                    | 0x71
                    | 0x72
                    | 0x73
                    | 0x74
                    | 0x75
                    | 0x76
                    | 0x77
                    | 0x78
                    | 0x79
                    | 0x7a
                    | 0x7b
                    | 0x7c
                    | 0x7d
                    | 0x7e
                    | 0x7f
                    | 0x80
                    | 0x81
            )
        );
        if !known {
            return Err(Error::Unsupported(format!(
                "unknown current key tag {:?}",
                key.first()
            )));
        }
        let Some(
            tag @ (0x70 | 0x73 | 0x74 | 0x75 | 0x76 | 0x77 | 0x78 | 0x79 | 0x7b | 0x7c | 0x7d
                | 0x7f),
        ) =
            key.first().copied()
        else {
            return Ok(());
        };
        let mut at = 1;
        let id = IndexId(read_ordered(key, &mut at)?);
        let expected = match tag {
            0x70 => IndexFamily::Scalar,
            0x73 => IndexFamily::ExactVector,
            0x74 => IndexFamily::SpatialPoint,
            0x79 => IndexFamily::QuantizedVector,
            0x7c => IndexFamily::SpatialGeometry,
            // Both of the vamana family's keyspaces: the node heads and the
            // adjacency records that were split out of them.
            0x7d | 0x7f => IndexFamily::VamanaGraph,
            _ => IndexFamily::Text,
        };
        match indexes.iter().find(|index| index.id == id) {
            Some(index) if index.family == expected && index.state == IndexState::Ready => {}
            Some(index) if index.family != expected => run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Mismatch,
                key: key.to_vec(),
                index: Some(id),
                entity: None,
                message: "derived namespace belongs to a different index family".into(),
            })?,
            Some(_) => run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: Some(id),
                entity: None,
                message: "derived entry belongs to an incompletely verified lifecycle".into(),
            })?,
            None => run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: Some(id),
                entity: None,
                message: "orphan derived index namespace".into(),
            })?,
        }
        Ok(())
    })?;

    let ready = indexes
        .iter()
        .filter(|i| i.state == IndexState::Ready)
        .cloned()
        .collect::<Vec<_>>();
    // The INDEPENDENT walk the live row-count records are checked against:
    // one tally per collection, counted from the primary keyspace this pass
    // is already walking, never from the record it is about to judge.
    let mut live_rows: BTreeMap<CollectionId, u64> = BTreeMap::new();
    let source = run.reader.clone();
    visit(&source, &[0x40], Some(&[0x41]), |key, row| {
        run.row(false)?;
        let id = row_id(key)?;
        *live_rows.entry(id.collection).or_default() += 1;
        let lid = layout_id(row)?;
        if lid >= header.next_layout {
            return Err(corrupt("row layout exceeds allocator"));
        }
        let next = catalogs
            .iter()
            .find(|(c, _)| c.id == id.collection)
            .map(|(_, next)| *next)
            .ok_or_else(|| corrupt("row belongs to unknown collection"))?;
        if id.sequence >= next {
            return Err(corrupt("row identity exceeds sequence allocator"));
        }
        let l = run.layout(lid)?;
        for (ordinal, (name, kind)) in l.fields.iter().enumerate() {
            let decoded = field(&l, row, name)?;
            let Kind::Vector(dimension) = kind else {
                continue;
            };
            if let crate::dense_v3::FieldValue::Vector {
                ordinal: found,
                dimension: found_dimension,
            } = decoded
            {
                if found != ordinal || found_dimension != *dimension {
                    return Err(corrupt("declared vector ordinal/dimension"));
                }
                let side_key = vector_key(id, ordinal);
                match run.read(&side_key)? {
                    Some(bytes) => {
                        if crate::index::vector::exact::validate_vector(&bytes, *dimension).is_err() {
                            run.issue(VerificationIssue {
                                class: IssueClass::Primary,
                                kind: IssueKind::Malformed,
                                key: side_key,
                                index: None,
                                entity: Some(id),
                                message: "authoritative vector sidecar is malformed".into(),
                            })?;
                        }
                    }
                    None => run.issue(VerificationIssue {
                        class: IssueClass::Primary,
                        kind: IssueKind::Missing,
                        key: side_key,
                        index: None,
                        entity: Some(id),
                        message: "authoritative declared vector sidecar missing".into(),
                    })?,
                }
            }
        }
        match field(&l, row, KEY_FIELD)? {
            crate::dense_v3::FieldValue::Inline(Value::String(external)) => {
                let map = mapping_key(id.collection, &external);
                let actual = run.read(&map)?;
                let expected = ordered(id.sequence);
                run.mismatch(
                    IssueClass::Derived,
                    &map,
                    None,
                    Some(id),
                    actual.as_deref(),
                    Some(&expected),
                    "external-key mapping",
                )?;
            }
            _ => return Err(corrupt("entity hidden external key")),
        }
        for i in ready.iter().filter(|i| i.collection == id.collection) {
            verify_expected(&mut run, i, id, &l, row)?;
        }
        Ok(())
    })?;
    verify_sidecars_and_mappings(&mut run)?;
    verify_row_counts(&mut run, &catalogs, &live_rows, ih)?;
    for i in &ready {
        verify_actual(&mut run, i)?;
    }
    verify_graph(
        &mut run,
        ih.is_some_and(|h| h.features & crate::index::graph::GRAPH_FEATURE != 0),
        ih.is_some_and(|h| {
            h.features & crate::index::graph::endpoints::ENDPOINT_FEATURE != 0
        }),
        ih.is_some_and(|h| h.features & crate::index::graph::EDGE_ID_FEATURE != 0),
    )?;
    if ih.is_some_and(|h| h.features & crate::index::graph::GRAPH_FEATURE != 0) {
        run.report.limitations.push("A primary edge and its reverse deleted together is indistinguishable from a legitimate unlink without an external manifest or operation log.");
    }
    run.reader.recheck_source().map_err(Error::from)?;
    run.report.complete = true;
    run.report.clean =
        run.report.catalog_issues + run.report.primary_issues + run.report.derived_issues == 0;
    Ok(run.report)
}

fn verify_index_mappings<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    indexes: &[IndexInfo],
) -> Result<()> {
    let source = run.reader.clone();
    visit(
        &source,
        &[catalog::COLLECTION_INDEX],
        Some(&tag_end(catalog::COLLECTION_INDEX)),
        |key, value| {
            run.row(true)?;
            let mut at = 1;
            let collection =
                CollectionId(u32::try_from(read_ordered(key, &mut at)?).map_err(corrupt)?);
            let id = IndexId(read_ordered(key, &mut at)?);
            if at != key.len() || collection.0 == 0 || id.0 == 0 || !value.is_empty() {
                return Err(corrupt("collection-index mapping"));
            }
            if !indexes
                .iter()
                .any(|info| info.id == id && info.collection == collection)
            {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Extra,
                    key: key.to_vec(),
                    index: Some(id),
                    entity: None,
                    message: "orphan collection-index mapping".into(),
                })?;
            }
            Ok(())
        },
    )?;
    let source = run.reader.clone();
    visit(
        &source,
        &[catalog::INDEX_NAME],
        Some(&tag_end(catalog::INDEX_NAME)),
        |key, value| {
            run.row(true)?;
            let mut at = 1;
            let collection =
                CollectionId(u32::try_from(read_ordered(key, &mut at)?).map_err(corrupt)?);
            let name = std::str::from_utf8(&key[at..]).map_err(corrupt)?;
            let mut value_at = 0;
            let id = IndexId(read_ordered(value, &mut value_at)?);
            if value_at != value.len() || collection.0 == 0 || id.0 == 0 {
                return Err(corrupt("index-name mapping"));
            }
            if !indexes
                .iter()
                .any(|info| info.id == id && info.collection == collection && info.name == name)
            {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Extra,
                    key: key.to_vec(),
                    index: Some(id),
                    entity: None,
                    message: "orphan index-name mapping".into(),
                })?;
            }
            Ok(())
        },
    )?;
    Ok(())
}

fn verify_sidecars_and_mappings<F: FnMut(&VerificationIssue)>(run: &mut Run<F>) -> Result<()> {
    let source = run.reader.clone();
    visit(&source, &[0x60], Some(&[0x61]), |key, value| {
        run.row(false)?;
        let mut at = 1;
        let collection = CollectionId(u32::try_from(read_ordered(key, &mut at)?).map_err(corrupt)?);
        let sequence = read_ordered(key, &mut at)?;
        let ordinal = usize::try_from(read_ordered(key, &mut at)?).map_err(corrupt)?;
        if at != key.len() || collection.0 == 0 || sequence == 0 {
            return Err(corrupt("vector sidecar key"));
        }
        let id = EntityId {
            collection,
            sequence,
        };
        let primary = row_key(id);
        let Some(row) = run.read(&primary)? else {
            run.issue(VerificationIssue {
                class: IssueClass::Primary,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: None,
                entity: Some(id),
                message: "authoritative vector sidecar survives a missing primary row".into(),
            })?;
            return Ok(());
        };
        let l = run.layout(layout_id(&row)?)?;
        let Some((name, Kind::Vector(dimension))) = l.fields.get(ordinal) else {
            run.issue(VerificationIssue {
                class: IssueClass::Primary,
                kind: IssueKind::Mismatch,
                key: key.to_vec(),
                index: None,
                entity: Some(id),
                message: "vector sidecar ordinal is absent or non-vector".into(),
            })?;
            return Ok(());
        };
        if crate::index::vector::exact::validate_vector(value, *dimension).is_err() {
            run.issue(VerificationIssue {
                class: IssueClass::Primary,
                kind: IssueKind::Malformed,
                key: key.to_vec(),
                index: None,
                entity: Some(id),
                message: "authoritative vector sidecar is malformed".into(),
            })?;
            return Ok(());
        }
        if !matches!(field(&l,&row,name)?,crate::dense_v3::FieldValue::Vector{ordinal:found,dimension:found_dimension} if found==ordinal&&found_dimension==*dimension)
        {
            run.issue(VerificationIssue {
                class: IssueClass::Primary,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: None,
                entity: Some(id),
                message: "vector sidecar exists for missing/null row field".into(),
            })?;
        }
        Ok(())
    })?;
    let source = run.reader.clone();
    visit(&source, &[0x20], Some(&[0x21]), |key, value| {
        run.row(true)?;
        let mut at = 1;
        let collection = CollectionId(u32::try_from(read_ordered(key, &mut at)?).map_err(corrupt)?);
        let external = std::str::from_utf8(&key[at..]).map_err(corrupt)?;
        let mut pos = 0;
        let sequence = read_ordered(value, &mut pos)?;
        if pos != value.len() || sequence == 0 {
            return Err(corrupt("external-key mapping identity"));
        }
        let id = EntityId {
            collection,
            sequence,
        };
        let primary = row_key(id);
        let Some(row) = run.read(&primary)? else {
            run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Extra,
                key: key.to_vec(),
                index: None,
                entity: Some(id),
                message: "external-key mapping has no primary row".into(),
            })?;
            return Ok(());
        };
        let l = run.layout(layout_id(&row)?)?;
        if !matches!(field(&l,&row,KEY_FIELD)?,crate::dense_v3::FieldValue::Inline(Value::String(found)) if found==external)
        {
            run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Mismatch,
                key: key.to_vec(),
                index: None,
                entity: Some(id),
                message: "external-key mapping disagrees with row".into(),
            })?;
        }
        Ok(())
    })?;
    Ok(())
}

fn verify_expected<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
    id: EntityId,
    l: &Layout,
    row: &[u8],
) -> Result<()> {
    match i.family {
        IndexFamily::Scalar => {
            let f = field(l, row, &i.field)?;
            let value = match &f {
                crate::dense_v3::FieldValue::Inline(v) => Some(v),
                crate::dense_v3::FieldValue::Null => Some(&Value::Null),
                crate::dense_v3::FieldValue::Missing => None,
                _ => return Err(corrupt("scalar field changed kind")),
            };
            // An EXPRESSION index stores `expression(field)`, not `field`
            // (catalog.rs `scalar_build_key_into`). The expected posting has
            // to be derived the same way, or every row whose stored value is
            // not already its own image reads as Derived/Missing here and as
            // an extra posting in `verify_actual`.
            let derived = i.expression.as_ref().map(|e| e.apply(value));
            let value = derived.as_ref().map_or(value, |v| v.as_ref());
            let encoded = crate::scalar_key::encode(&i.kind, value)?;
            let key = catalog::skey(i, &encoded, id.sequence);
            let actual = run.read_index(i, &key)?;
            run.mismatch(
                IssueClass::Derived,
                &key,
                Some(i.id),
                Some(id),
                actual.as_deref(),
                Some(&[]),
                "scalar posting",
            )?;
        }
        IndexFamily::ExactVector => {
            if let crate::dense_v3::FieldValue::Vector { ordinal, dimension } =
                field(l, row, &i.field)?
            {
                if dimension != crate::index::vector::exact::dimension(i)? {
                    return Err(corrupt("vector dimension changed"));
                }
                let side_key = vector_key(id, ordinal);
                let Some(side) = run.read(&side_key)? else {
                    run.issue(VerificationIssue {
                        class: IssueClass::Primary,
                        kind: IssueKind::Missing,
                        key: side_key,
                        index: Some(i.id),
                        entity: Some(id),
                        message: "authoritative vector sidecar missing".into(),
                    })?;
                    return Ok(());
                };
                if crate::index::vector::exact::validate_vector(&side, dimension).is_err() {
                    // The authoritative-row pass already reports this sidecar
                    // as primary damage. It cannot support a certified index
                    // rebuild, but the remaining namespaces are still checked.
                    return Ok(());
                }
                let expected = crate::index::vector::exact::encode_locator(l.id as u32, ordinal)?;
                let key = crate::index::vector::exact::locator_key(i.id, id.sequence);
                let actual = run.read(&key)?;
                run.mismatch(
                    IssueClass::Derived,
                    &key,
                    Some(i.id),
                    Some(id),
                    actual.as_deref(),
                    Some(&expected),
                    "vector locator",
                )?;
            }
        }
        IndexFamily::QuantizedVector => {
            let expected = quantized_expected(run, i, id, l, row)?;
            if let Some(expected) = expected {
                let key = crate::index::vector::quantized::entry_key(i.id, id.sequence);
                let actual = run.read(&key)?;
                run.mismatch(
                    IssueClass::Derived,
                    &key,
                    Some(i.id),
                    Some(id),
                    actual.as_deref(),
                    Some(&expected),
                    "quantized vector entry",
                )?;
            }
        }
        // The node record IS the HEAD, derived from the row exactly as the
        // quantized entry is, so it is compared whole and the same way. The
        // ADJACENCY record beside it is derived from no one row -- it is the
        // index's own structure -- and what is checked about it is the
        // closure invariant, in `verify_actual` below.
        IndexFamily::VamanaGraph => {
            let expected = quantized_expected(run, i, id, l, row)?;
            if let Some(expected) = expected {
                let key = crate::index::vector::graph::node_key(i.id, id.sequence);
                let actual = run.read(&key)?;
                run.mismatch(
                    IssueClass::Derived,
                    &key,
                    Some(i.id),
                    Some(id),
                    actual.as_deref(),
                    Some(&expected),
                    "vamana node head",
                )?;
            }
        }
        IndexFamily::SpatialPoint => {
            let f = field(l, row, &i.field)?;
            if let crate::dense_v3::FieldValue::Inline(v) = f {
                let mut doc = serde_json::Map::new();
                doc.insert(i.field.clone(), v);
                if let Some(p) = crate::index::spatial::point::selected_point(&Value::Object(doc), &i.field)? {
                    let e = crate::index::spatial::point::point_entry(i, id, p);
                    let a = run.read_index(i, &e.key)?;
                    run.mismatch(
                        IssueClass::Derived,
                        &e.key,
                        Some(i.id),
                        Some(id),
                        a.as_deref(),
                        Some(&e.value),
                        "spatial posting",
                    )?;
                }
            }
        }
        IndexFamily::SpatialGeometry => {
            let f = field(l, row, &i.field)?;
            if let crate::dense_v3::FieldValue::Inline(v) = f {
                let mut doc = serde_json::Map::new();
                doc.insert(i.field.clone(), v);
                if let Some(g) =
                    crate::index::spatial::geometry_index::selected_geometry(&Value::Object(doc), &i.field)?
                {
                    for e in crate::index::spatial::geometry_index::geometry_entries(i, id, &g)? {
                        let a = run.read_index(i, &e.key)?;
                        run.mismatch(
                            IssueClass::Derived,
                            &e.key,
                            Some(i.id),
                            Some(id),
                            a.as_deref(),
                            Some(&e.value),
                            "spatial geometry posting",
                        )?;
                    }
                }
            }
        }
        IndexFamily::Text => {
            let f = field(l, row, &i.field)?;
            if let crate::dense_v3::FieldValue::Inline(Value::String(text)) = f {
                let a = crate::index::text::analyze_value(i, &text)?;
                // Runs form: the postings are judged from the index side
                // (`verify_text_runs`), which needs this count.
                let runs_form = run.text_runs(i)?;
                if runs_form {
                    *run.text_expected.entry(i.id.0).or_default() += a.terms.len() as u64;
                }
                for (term, tf) in &a.terms {
                    if runs_form {
                        break;
                    }
                    let key = crate::index::text::posting_key(i.id, term, id.sequence);
                    let mut actual = run.read(&key)?;
                    // No head row: the posting may be packed inside a segment.
                    // A head row that IS present overrides the segment, so it
                    // is compared as it stands -- including the `tf = 0`
                    // tombstone, which reads as a missing posting.
                    if actual.is_none() {
                        actual = segment_tf(run, i, term, id.sequence)?
                            .map(|packed| packed.to_be_bytes().to_vec());
                    }
                    run.mismatch(
                        IssueClass::Derived,
                        &key,
                        Some(i.id),
                        Some(id),
                        actual.as_deref(),
                        Some(&tf.to_be_bytes()),
                        "text posting",
                    )?;
                }
                let key = crate::index::text::norm_key(i.id, id.sequence);
                let mut actual = run.read(&key)?;
                // No head row: the length may be packed inside a `0x7B`
                // block. A head row that IS present overrides the block and
                // is compared as it stands -- including the EMPTY value, the
                // tombstone a delete of a folded document leaves, which reads
                // here as a missing norm for text that still exists.
                if actual.is_none() {
                    actual = packed_norm(run, i, id.sequence)?
                        .map(|length| length.to_be_bytes().to_vec());
                }
                run.mismatch(
                    IssueClass::Derived,
                    &key,
                    Some(i.id),
                    Some(id),
                    actual.as_deref(),
                    Some(&a.length.to_be_bytes()),
                    "text norm",
                )?;
            }
        }
    }
    Ok(())
}

/// The head both approximate families derive from one row: the locator into
/// the immutable f32 sidecar and the int8 codes of that sidecar. One
/// function, because the two families must agree byte for byte about what a
/// row's code is, and a second derivation could drift from the first.
fn quantized_expected<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    index: &IndexInfo,
    id: EntityId,
    layout: &Layout,
    row: &[u8],
) -> Result<Option<Vec<u8>>> {
    let expected_dimension = match index.family {
        IndexFamily::VamanaGraph => crate::index::vector::graph::dimension(index)?,
        _ => crate::index::vector::quantized::dimension(index)?,
    };
    let field = field(layout, row, &index.field)?;
    let crate::dense_v3::FieldValue::Vector { ordinal, dimension } = field else {
        return Ok(None);
    };
    if dimension != expected_dimension
        || !matches!(layout.fields.get(ordinal),Some((name,Kind::Vector(found))) if name==&index.field && *found==dimension)
    {
        return Err(corrupt(
            "quantized vector row locator field/layout mismatch",
        ));
    }
    let side_key = vector_key(id, ordinal);
    let Some(sidecar) = run.read(&side_key)? else {
        // The authoritative row pass reports the missing sidecar.
        return Ok(None);
    };
    if crate::index::vector::exact::validate_vector(&sidecar, dimension).is_err() {
        // The authoritative row pass reports malformed vector bytes.
        return Ok(None);
    }
    let locator =
        crate::index::vector::exact::encode_locator(u32::try_from(layout.id).map_err(corrupt)?, ordinal)?;
    crate::index::vector::quantized::encode_entry(locator, &sidecar, dimension).map(Some)
}

fn primary_field<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
    seq: u64,
) -> Result<Option<(EntityId, Layout, Vec<u8>)>> {
    let id = EntityId {
        collection: i.collection,
        sequence: seq,
    };
    let key = row_key(id);
    let Some(row) = run.read(&key)? else {
        run.issue(VerificationIssue {
            class: IssueClass::Derived,
            kind: IssueKind::Extra,
            key,
            index: Some(i.id),
            entity: Some(id),
            message: "derived entry has no primary row".into(),
        })?;
        return Ok(None);
    };
    let l = run.layout(layout_id(&row)?)?;
    Ok(Some((id, l, row)))
}
fn verify_actual<F: FnMut(&VerificationIssue)>(run: &mut Run<F>, i: &IndexInfo) -> Result<()> {
    match i.family {
        IndexFamily::Scalar => {
            let p = catalog::ikey(catalog::SCALAR, i.id);
            let end = prefix_end(&p);
            let source = run.reader.clone();
            let mut last_unique_value: Option<Vec<u8>> = None;
            visit_index(&source, i, &p, end.as_deref(), |key, value| {
                run.row(true)?;
                let (_, n) = match crate::scalar_key::decode(&i.kind, &key[p.len()..]) {
                    Ok(decoded) => decoded,
                    Err(_) => {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Malformed,
                            key: key.to_vec(),
                            index: Some(i.id),
                            entity: None,
                            message: "scalar posting key is malformed".into(),
                        })?;
                        return Ok(());
                    }
                };
                let encoded = &key[p.len()..p.len() + n];
                if i.unique && encoded != [0] {
                    if last_unique_value.as_deref() == Some(encoded) {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Mismatch,
                            key: key.to_vec(),
                            index: Some(i.id),
                            entity: None,
                            message: "unique scalar value names multiple entities".into(),
                        })?;
                    }
                    last_unique_value = Some(encoded.to_vec());
                }
                let mut at = p.len() + n;
                let seq = match read_ordered(key, &mut at) {
                    Ok(seq) => seq,
                    Err(_) => {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Malformed,
                            key: key.to_vec(),
                            index: Some(i.id),
                            entity: None,
                            message: "scalar posting entity suffix is malformed".into(),
                        })?;
                        return Ok(());
                    }
                };
                if at != key.len() || !value.is_empty() {
                    run.issue(VerificationIssue {
                        class: IssueClass::Derived,
                        kind: IssueKind::Malformed,
                        key: key.to_vec(),
                        index: Some(i.id),
                        entity: None,
                        message: "scalar posting key/value is malformed".into(),
                    })?;
                    return Ok(());
                }
                if let Some((id, l, row)) = primary_field(run, i, seq)? {
                    let f = field(&l, &row, &i.field)?;
                    let v = match &f {
                        crate::dense_v3::FieldValue::Inline(v) => Some(v),
                        crate::dense_v3::FieldValue::Null => Some(&Value::Null),
                        crate::dense_v3::FieldValue::Missing => None,
                        _ => return Err(corrupt("scalar field changed kind")),
                    };
                    // The same derivation as `verify_expected` and
                    // `scalar_build_key_into`: the posting holds the
                    // expression's image of the field, never the field.
                    let derived = i.expression.as_ref().map(|x| x.apply(v));
                    let v = derived.as_ref().map_or(v, |x| x.as_ref());
                    let e = crate::scalar_key::encode(&i.kind, v)?;
                    let want = catalog::skey(i, &e, seq);
                    run.mismatch(
                        IssueClass::Derived,
                        key,
                        Some(i.id),
                        Some(id),
                        Some(value),
                        (want == key).then_some(&[]),
                        "extra/mismatched scalar posting",
                    )?;
                }
                Ok(())
            })?;
        }
        IndexFamily::ExactVector => {
            let p = crate::index::vector::exact::locator_prefix(i.id);
            let end = prefix_end(&p);
            let source = run.reader.clone();
            visit(&source, &p, end.as_deref(), |key, value| {
                run.row(true)?;
                let mut at = p.len();
                let seq = match read_ordered(key, &mut at) {
                    Ok(seq) => seq,
                    Err(_) => {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Malformed,
                            key: key.to_vec(),
                            index: Some(i.id),
                            entity: None,
                            message: "vector locator key is malformed".into(),
                        })?;
                        return Ok(());
                    }
                };
                if at != key.len() {
                    run.issue(VerificationIssue {
                        class: IssueClass::Derived,
                        kind: IssueKind::Malformed,
                        key: key.to_vec(),
                        index: Some(i.id),
                        entity: None,
                        message: "vector locator key is malformed".into(),
                    })?;
                    return Ok(());
                }
                if crate::index::vector::exact::decode_locator(value).is_err() {
                    run.issue(VerificationIssue {
                        class: IssueClass::Derived,
                        kind: IssueKind::Malformed,
                        key: key.to_vec(),
                        index: Some(i.id),
                        entity: Some(EntityId {
                            collection: i.collection,
                            sequence: seq,
                        }),
                        message: "vector locator value is malformed".into(),
                    })?;
                    return Ok(());
                }
                if let Some((id, l, row)) = primary_field(run, i, seq)? {
                    let f = field(&l, &row, &i.field)?;
                    let expected = match f {
                        crate::dense_v3::FieldValue::Vector { ordinal, dimension }
                            if dimension == crate::index::vector::exact::dimension(i)? =>
                        {
                            Some(crate::index::vector::exact::encode_locator(l.id as u32, ordinal)?)
                        }
                        crate::dense_v3::FieldValue::Missing
                        | crate::dense_v3::FieldValue::Null => None,
                        _ => return Err(corrupt("vector locator primary kind")),
                    };
                    run.mismatch(
                        IssueClass::Derived,
                        key,
                        Some(i.id),
                        Some(id),
                        Some(value),
                        expected.as_ref().map(|v| v.as_slice()),
                        "extra/mismatched vector locator",
                    )?;
                }
                Ok(())
            })?;
        }
        IndexFamily::QuantizedVector => {
            let p = crate::index::vector::quantized::entry_prefix(i.id);
            let end = prefix_end(&p);
            let source = run.reader.clone();
            visit(&source, &p, end.as_deref(), |key, value| {
                run.row(true)?;
                let mut at = p.len();
                let seq = match read_ordered(key, &mut at) {
                    Ok(seq) if at == key.len() => seq,
                    _ => {
                        malformed(
                            run,
                            IssueClass::Derived,
                            key,
                            Some(i.id),
                            None,
                            "quantized vector entry key is malformed",
                        )?;
                        return Ok(());
                    }
                };
                let dimension = crate::index::vector::quantized::dimension(i)?;
                if crate::index::vector::quantized::decode_entry(value, dimension).is_err() {
                    malformed(
                        run,
                        IssueClass::Derived,
                        key,
                        Some(i.id),
                        Some(EntityId {
                            collection: i.collection,
                            sequence: seq,
                        }),
                        "quantized vector entry value is malformed",
                    )?;
                    return Ok(());
                }
                if let Some((id, layout, row)) = primary_field(run, i, seq)? {
                    let expected = quantized_expected(run, i, id, &layout, &row)?;
                    run.mismatch(
                        IssueClass::Derived,
                        key,
                        Some(i.id),
                        Some(id),
                        Some(value),
                        expected.as_deref(),
                        "extra/mismatched quantized vector entry",
                    )?;
                }
                Ok(())
            })?;
        }
        // FOUR claims about the family's two keyspaces, each against an
        // INDEPENDENT source: the `0x7D` header is well formed and its entry
        // point is a node that exists; every `0x7D` node record IS the HEAD
        // the row derives (the same oracle the quantized family uses); every
        // node has exactly one `0x7F` adjacency record and every adjacency
        // record has its node; and the neighbour relation is CLOSED and
        // SYMMETRIC -- every named neighbour has a node record and names this
        // node back in ITS adjacency record. The last is the one that says a
        // delete stranded no list, and it is paid for in point reads (at most
        // `DEGREE` per node), which is the budget that exists to bound it.
        //
        // The two keyspaces are walked separately because they are separate
        // ranges; keying both by the same `(index, sequence)` is what lets
        // each walk name the other's key without a search.
        IndexFamily::VamanaGraph => {
            let dimension = crate::index::vector::graph::dimension(i)?;
            let p = crate::index::vector::graph::node_prefix(i.id);
            let end = prefix_end(&p);
            let source = run.reader.clone();
            // A Register file keeps the graph header as `vENT`, not as the
            // node keyspace's record 0.
            if run.sup.is_some() {
                let key = crate::supportive::schema::vamana_key(i.id.0);
                if let Some(bytes) = run.entry(&key, &[])? {
                    if let Ok(header) = crate::index::vector::graph::decode_header(&bytes) {
                        let entry = crate::index::vector::graph::node_key(i.id, header.entry);
                        if header.entry != 0 && run.read(&entry)?.is_none() {
                            run.issue(VerificationIssue {
                                class: IssueClass::Derived,
                                kind: IssueKind::Missing,
                                key: entry,
                                index: Some(i.id),
                                entity: None,
                                message: "vamana graph entry point has no node record".into(),
                            })?;
                        }
                    }
                }
            }
            visit(&source, &p, end.as_deref(), |key, value| {
                run.row(true)?;
                let mut at = p.len();
                let seq = match read_ordered(key, &mut at) {
                    Ok(seq) if at == key.len() => seq,
                    _ => {
                        malformed(
                            run,
                            IssueClass::Derived,
                            key,
                            Some(i.id),
                            None,
                            "vamana node key is malformed",
                        )?;
                        return Ok(());
                    }
                };
                if seq == 0 {
                    let header = match crate::index::vector::graph::decode_header(value) {
                        Ok(header) => header,
                        Err(_) => {
                            malformed(
                                run,
                                IssueClass::Derived,
                                key,
                                Some(i.id),
                                None,
                                "vamana graph header is malformed",
                            )?;
                            return Ok(());
                        }
                    };
                    if header.entry != 0 {
                        let entry = crate::index::vector::graph::node_key(i.id, header.entry);
                        if run.read(&entry)?.is_none() {
                            run.issue(VerificationIssue {
                                class: IssueClass::Derived,
                                kind: IssueKind::Missing,
                                key: entry,
                                index: Some(i.id),
                                entity: None,
                                message: "vamana graph entry point has no node record".into(),
                            })?;
                        }
                    }
                    return Ok(());
                }
                match crate::index::vector::graph::decode_head(value, dimension) {
                    Ok(head) => {
                        if let Some((id, layout, row)) = primary_field(run, i, seq)? {
                            let expected = quantized_expected(run, i, id, &layout, &row)?;
                            run.mismatch(
                                IssueClass::Derived,
                                key,
                                Some(i.id),
                                Some(id),
                                Some(head),
                                expected.as_deref(),
                                "extra/mismatched vamana node head",
                            )?;
                        }
                    }
                    Err(_) => {
                        malformed(
                            run,
                            IssueClass::Derived,
                            key,
                            Some(i.id),
                            Some(EntityId {
                                collection: i.collection,
                                sequence: seq,
                            }),
                            "vamana node record is malformed",
                        )?;
                        return Ok(());
                    }
                }
                // One node, one adjacency record. A node without one is a
                // half-written link, which nothing may walk over silently.
                let list = crate::index::vector::graph::adjacency_key(i.id, seq);
                if run.read(&list)?.is_none() {
                    run.issue(VerificationIssue {
                        class: IssueClass::Derived,
                        kind: IssueKind::Missing,
                        key: list,
                        index: Some(i.id),
                        entity: Some(EntityId {
                            collection: i.collection,
                            sequence: seq,
                        }),
                        message: "vamana node has no adjacency record".into(),
                    })?;
                }
                Ok(())
            })?;
            let a = crate::index::vector::graph::adjacency_prefix(i.id);
            let end = prefix_end(&a);
            let source = run.reader.clone();
            visit(&source, &a, end.as_deref(), |key, value| {
                run.row(true)?;
                let mut at = a.len();
                let seq = match read_ordered(key, &mut at) {
                    Ok(seq) if at == key.len() && seq != 0 => seq,
                    _ => {
                        malformed(
                            run,
                            IssueClass::Derived,
                            key,
                            Some(i.id),
                            None,
                            "vamana adjacency key is malformed",
                        )?;
                        return Ok(());
                    }
                };
                let entity = EntityId {
                    collection: i.collection,
                    sequence: seq,
                };
                let adjacency = match crate::index::vector::graph::decode_adjacency(value, seq) {
                    Ok(adjacency) => adjacency,
                    Err(_) => {
                        malformed(
                            run,
                            IssueClass::Derived,
                            key,
                            Some(i.id),
                            Some(entity),
                            "vamana adjacency record is malformed",
                        )?;
                        return Ok(());
                    }
                };
                // An adjacency record whose node is gone is the other half of
                // the same claim: the two keyspaces hold the same sequences.
                let node = crate::index::vector::graph::node_key(i.id, seq);
                if run.read(&node)?.is_none() {
                    run.issue(VerificationIssue {
                        class: IssueClass::Derived,
                        kind: IssueKind::Missing,
                        key: node,
                        index: Some(i.id),
                        entity: Some(entity),
                        message: "vamana adjacency record has no node record".into(),
                    })?;
                    return Ok(());
                }
                for neighbour in adjacency.sequences() {
                    let other = crate::index::vector::graph::node_key(i.id, neighbour);
                    if run.read(&other)?.is_none() {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Missing,
                            key: other,
                            index: Some(i.id),
                            entity: Some(entity),
                            message: "vamana neighbour list names a node with no record".into(),
                        })?;
                        continue;
                    }
                    let back = crate::index::vector::graph::adjacency_key(i.id, neighbour);
                    let names_back = run.read(&back)?.is_some_and(|bytes| {
                        crate::index::vector::graph::decode_adjacency(&bytes, neighbour)
                            .is_ok_and(|back| back.sequences().any(|other| other == seq))
                    });
                    if !names_back {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Mismatch,
                            key: back,
                            index: Some(i.id),
                            entity: Some(entity),
                            message: "vamana neighbour relation is not symmetric".into(),
                        })?;
                    }
                }
                Ok(())
            })?;
        }
        IndexFamily::SpatialPoint => {
            let p = crate::index::spatial::point::posting_prefix(i.id);
            let end = prefix_end(&p);
            let source = run.reader.clone();
            visit_index(&source, i, &p, end.as_deref(), |key, value| {
                run.row(true)?;
                let (_, seq, _) = match crate::index::spatial::point::decode_posting(&p, key, value) {
                    Ok(decoded) => decoded,
                    Err(_) => {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Malformed,
                            key: key.to_vec(),
                            index: Some(i.id),
                            entity: None,
                            message: "spatial posting key/value is malformed".into(),
                        })?;
                        return Ok(());
                    }
                };
                if let Some((id, l, row)) = primary_field(run, i, seq)? {
                    let f = field(&l, &row, &i.field)?;
                    let expected = if let crate::dense_v3::FieldValue::Inline(v) = f {
                        let mut d = serde_json::Map::new();
                        d.insert(i.field.clone(), v);
                        crate::index::spatial::point::selected_point(&Value::Object(d), &i.field)?
                            .map(|p| crate::index::spatial::point::point_entry(i, id, p))
                    } else {
                        None
                    };
                    let good = expected
                        .as_ref()
                        .is_some_and(|e| e.key == key && e.value.as_slice() == value);
                    run.mismatch(
                        IssueClass::Derived,
                        key,
                        Some(i.id),
                        Some(id),
                        Some(value),
                        good.then_some(value),
                        "extra/mismatched spatial posting",
                    )?;
                }
                Ok(())
            })?;
        }
        IndexFamily::SpatialGeometry => {
            let p = crate::index::spatial::geometry_index::posting_prefix(i.id);
            let end = prefix_end(&p);
            let source = run.reader.clone();
            visit_index(&source, i, &p, end.as_deref(), |key, value| {
                run.row(true)?;
                let (_, _, seq, _) = match crate::index::spatial::geometry_index::decode_posting(&p, key, value) {
                    Ok(decoded) => decoded,
                    Err(_) => {
                        run.issue(VerificationIssue {
                            class: IssueClass::Derived,
                            kind: IssueKind::Malformed,
                            key: key.to_vec(),
                            index: Some(i.id),
                            entity: None,
                            message: "spatial geometry posting key/value is malformed".into(),
                        })?;
                        return Ok(());
                    }
                };
                if let Some((id, l, row)) = primary_field(run, i, seq)? {
                    let f = field(&l, &row, &i.field)?;
                    let expected_entries = if let crate::dense_v3::FieldValue::Inline(v) = f {
                        let mut d = serde_json::Map::new();
                        d.insert(i.field.clone(), v);
                        match crate::index::spatial::geometry_index::selected_geometry(
                            &Value::Object(d),
                            &i.field,
                        )? {
                            Some(g) => crate::index::spatial::geometry_index::geometry_entries(i, id, &g)?,
                            None => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    };
                    let good = expected_entries
                        .iter()
                        .any(|e| e.key == key && e.value.as_slice() == value);
                    run.mismatch(
                        IssueClass::Derived,
                        key,
                        Some(i.id),
                        Some(id),
                        Some(value),
                        good.then_some(value),
                        "extra/mismatched spatial geometry posting",
                    )?;
                }
                Ok(())
            })?;
        }
        IndexFamily::Text => verify_text_actual(run, i)?,
    }
    Ok(())
}
fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut v = prefix.to_vec();
    for i in (0..v.len()).rev() {
        if v[i] != 255 {
            v[i] += 1;
            v.truncate(i + 1);
            return Some(v);
        }
    }
    None
}


/// The packed term frequency of one `(term, document)` pair, or `None`.
///
/// Segments of a term are keyed by the LAST sequence they hold, so the first
/// key at or after `prefix ++ ordered(sequence)` is the only segment that can
/// contain this document; the rest of the range is walked but not read.
fn segment_tf<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
    term: &str,
    sequence: u64,
) -> Result<Option<u32>> {
    let prefix = crate::index::text::segments::segment_prefix(i.id, term);
    let mut start = prefix.clone();
    start.extend(ordered(sequence));
    let end = prefix_end(&prefix);
    let source = run.reader.clone();
    let mut found = None;
    let mut first = true;
    visit(&source, &start, end.as_deref(), |_, value| {
        if !first {
            return Ok(());
        }
        first = false;
        if let Ok(postings) = crate::index::text::segments::decode(value) {
            found = postings
                .into_iter()
                .find(|(candidate, _)| *candidate == sequence)
                .map(|(_, frequency)| frequency);
        }
        Ok(())
    })?;
    Ok(found)
}

/// Structural pass over the packed norm tier (`0x7B`).
///
/// Every block key must name its block; every value must decode (Law 5 lives
/// in `text_segments::decode_norm_block`); every entry must land in the block
/// its key names; and no two blocks may claim the same document. Returns the
/// `(documents, tokens)` the packed tier contributes to the corpus counters --
/// entries a head `0x76` row overrides are left to the head pass, including
/// the tombstone, which counts for neither.
///
/// Sacrifice (Law 4), the same one the packed posting pass already names: one
/// point read per packed norm to learn whether a head row overrides it. The
/// cross-check against the authoritative primary text is a SAMPLE -- the first
/// and last entry of every block, plus every entry whose sequence is a
/// multiple of 64 -- because the packed posting pass already re-analyzes the
/// primary text of every folded posting, and a second full pass would double
/// the verifier's read cost to re-derive the token count of text it has just
/// tokenized. A block whose lengths were rewritten wholesale still fails at
/// its samples and at the corpus counters, which are reconstructed from EVERY
/// entry, not from the sample.
fn verify_text_norm_blocks<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
) -> Result<(u64, u64)> {
    let p = crate::index::text::index_prefix(crate::index::text::segments::NORM_BLOCK, i.id);
    let end = prefix_end(&p);
    let source = run.reader.clone();
    let mut previous: Option<u64> = None;
    let mut entries: Vec<(u64, u32, bool)> = Vec::new();
    let mut decoded = Vec::new();
    visit(&source, &p, end.as_deref(), |key, value| {
        run.row(true)?;
        let mut at = p.len();
        let block = match read_ordered(key, &mut at) {
            Ok(block) if at == key.len() => block,
            _ => {
                return malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text norm block key is malformed",
                );
            }
        };
        if previous.is_some_and(|previous| previous >= block) {
            return malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text norm blocks do not ascend",
            );
        }
        previous = Some(block);
        if crate::index::text::segments::decode_norm_block(value, &mut decoded).is_err() {
            return malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text norm block value is malformed",
            );
        }
        let base = block
            .checked_mul(crate::index::text::segments::NORM_BLOCK_SPAN)
            .ok_or_else(|| corrupt("text norm block base"))?;
        let last = decoded.len().saturating_sub(1);
        for (at, (slot, length)) in decoded.iter().enumerate() {
            let sequence = base
                .checked_add(*slot as u64)
                .ok_or_else(|| corrupt("text norm block sequence"))?;
            if sequence == 0 {
                return malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text norm block names document zero",
                );
            }
            let sampled = at == 0 || at == last || sequence % 64 == 0;
            entries.push((sequence, *length, sampled));
        }
        Ok(())
    })?;

    let (mut documents, mut tokens) = (0u64, 0u64);
    for (sequence, length, sampled) in entries {
        let head = run.read(&crate::index::text::norm_key(i.id, sequence))?;
        if head.is_some() {
            // A head row overrides this packed length; the head pass owns it,
            // and an empty head row says the document is gone.
            continue;
        }
        documents = documents
            .checked_add(1)
            .ok_or_else(|| corrupt("text corpus documents"))?;
        tokens = tokens
            .checked_add(u64::from(length))
            .ok_or_else(|| corrupt("text corpus tokens"))?;
        if !sampled {
            continue;
        }
        if let Some((id, layout, row)) = primary_field(run, i, sequence)? {
            let expected = match field(&layout, &row, &i.field)? {
                crate::dense_v3::FieldValue::Inline(Value::String(text)) => {
                    Some(crate::index::text::analyze_value(i, &text)?.length)
                }
                _ => None,
            };
            run.mismatch(
                IssueClass::Derived,
                &crate::index::text::segments::norm_block_key(
                    i.id,
                    crate::index::text::segments::norm_block_of(sequence),
                ),
                Some(i.id),
                Some(id),
                Some(&length.to_be_bytes()),
                expected
                    .as_ref()
                    .map(|n| n.to_be_bytes())
                    .as_ref()
                    .map(|b| b.as_slice()),
                "extra/mismatched packed text norm",
            )?;
        }
    }
    Ok((documents, tokens))
}

/// The length a `0x7B` block holds for one document, if any.
fn packed_norm<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
    sequence: u64,
) -> Result<Option<u32>> {
    let key = crate::index::text::segments::norm_block_key(
        i.id,
        crate::index::text::segments::norm_block_of(sequence),
    );
    let Some(value) = run.read(&key)? else {
        return Ok(None);
    };
    Ok(crate::index::text::segments::norm_in_block(&value, sequence).unwrap_or(None))
}

fn index_has_norm_blocks<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
) -> Result<bool> {
    let prefix = crate::index::text::index_prefix(crate::index::text::segments::NORM_BLOCK, i.id);
    let end = prefix_end(&prefix);
    let source = run.reader.clone();
    let mut any = false;
    visit(&source, &prefix, end.as_deref(), |_, _| {
        any = true;
        Ok(())
    })?;
    Ok(any)
}

fn index_has_segments<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
) -> Result<bool> {
    let prefix = crate::index::text::index_prefix(crate::index::text::segments::SEGMENT, i.id);
    let end = prefix_end(&prefix);
    let source = run.reader.clone();
    let mut any = false;
    visit(&source, &prefix, end.as_deref(), |_, _| {
        any = true;
        Ok(())
    })?;
    Ok(any)
}

/// Document frequency as the two tiers actually spell it: every head row with
/// a nonzero frequency, plus every packed posting no head row overrides.
///
/// Sacrifice (Law 4): this recount costs one point read per packed posting on
/// top of the pass that produced it. Verification is an explicit, budgeted,
/// offline operation and the alternative -- believing the stored count -- is
/// not verification.
fn merged_df<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
    term: &str,
) -> Result<u64> {
    let mut count = 0u64;
    let head = crate::index::text::posting_prefix(i.id, term);
    let head_end = prefix_end(&head);
    let source = run.reader.clone();
    visit(&source, &head, head_end.as_deref(), |_, value| {
        if crate::index::text::decode_u32(value, "text posting").is_ok_and(|tf| tf != 0) {
            count = count
                .checked_add(1)
                .ok_or_else(|| corrupt("text df overflow"))?;
        }
        Ok(())
    })?;
    let segments = crate::index::text::segments::segment_prefix(i.id, term);
    let segments_end = prefix_end(&segments);
    let source = run.reader.clone();
    let mut decoded = Vec::new();
    let mut sequences = Vec::new();
    visit(&source, &segments, segments_end.as_deref(), |_, value| {
        if crate::index::text::segments::decode_into(value, &mut decoded).is_ok() {
            sequences.extend(decoded.iter().map(|(sequence, _)| *sequence));
        }
        Ok(())
    })?;
    for sequence in sequences {
        if run
            .read(&crate::index::text::posting_key(i.id, term, sequence))?
            .is_none()
        {
            count = count
                .checked_add(1)
                .ok_or_else(|| corrupt("text df overflow"))?;
        }
    }
    Ok(count)
}

/// Structural pass over the packed tier.
///
/// Every segment key must name a term and the last sequence its value holds;
/// every value must decode (Law 5 lives in `text_segments::decode`); segments
/// of one term must be disjoint and ascending; and every packed posting no
/// head row overrides must agree with the authoritative primary text.
fn verify_text_segments<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    i: &IndexInfo,
) -> Result<()> {
    let p = crate::index::text::index_prefix(crate::index::text::segments::SEGMENT, i.id);
    let end = prefix_end(&p);
    let source = run.reader.clone();
    let mut term = String::new();
    let mut previous: Option<u64> = None;
    let mut checks: Vec<(String, u64, u32)> = Vec::new();
    visit(&source, &p, end.as_deref(), |key, value| {
        run.row(true)?;
        let tail = &key[p.len()..];
        let Some(zero) = tail.iter().position(|b| *b == 0) else {
            return malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text segment term terminator is malformed",
            );
        };
        let Ok(t) = std::str::from_utf8(&tail[..zero]) else {
            return malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text segment term is not UTF-8",
            );
        };
        let mut at = p.len() + zero + 1;
        let last = match read_ordered(key, &mut at) {
            Ok(last) if at == key.len() && last != 0 => last,
            _ => {
                return malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text segment identity is malformed",
                );
            }
        };
        if t != term {
            term = t.into();
            previous = None;
        }
        let postings = match crate::index::text::segments::decode(value) {
            Ok(postings) => postings,
            Err(_) => {
                return malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text segment value is malformed",
                );
            }
        };
        if postings.last().map(|(sequence, _)| *sequence) != Some(last)
            || previous.is_some_and(|previous| {
                postings.first().is_none_or(|(first, _)| previous >= *first)
            })
        {
            return malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text segments overlap or disagree with their keys",
            );
        }
        previous = Some(last);
        for (sequence, frequency) in postings {
            checks.push((t.to_owned(), sequence, frequency));
        }
        Ok(())
    })?;
    for (term, sequence, frequency) in checks {
        let key = crate::index::text::posting_key(i.id, &term, sequence);
        if run.read(&key)?.is_some() {
            // A head row overrides this packed posting; the head pass owns it.
            continue;
        }
        if let Some((id, layout, row)) = primary_field(run, i, sequence)? {
            let expected = match field(&layout, &row, &i.field)? {
                crate::dense_v3::FieldValue::Inline(Value::String(text)) => {
                    crate::index::text::analyze_value(i, &text)?
                        .terms
                        .get(&term)
                        .copied()
                }
                _ => None,
            };
            run.mismatch(
                IssueClass::Derived,
                &crate::index::text::segments::segment_key(i.id, &term, sequence),
                Some(i.id),
                Some(id),
                Some(&frequency.to_be_bytes()),
                expected
                    .as_ref()
                    .map(|n| n.to_be_bytes())
                    .as_ref()
                    .map(|b| b.as_slice()),
                "extra/mismatched packed text posting",
            )?;
        }
    }
    Ok(())
}

/// The first entry at or after `start` and before `end`, through the
/// verifier's own reader: one descent.
fn first_entry<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    start: &[u8],
    end: Option<&[u8]>,
) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
    if end.is_some_and(|end| end <= start) {
        return Ok(None);
    }
    run.report.point_reads = run
        .report
        .point_reads
        .checked_add(1)
        .ok_or_else(|| corrupt("verifier read count"))?;
    if run.report.point_reads > run.limits.max_point_reads {
        return Err(Error::Kernel(kernel::Error::ResourceLimit(
            "index verifier point-read budget exceeded",
        )));
    }
    let mut found = None;
    let outcome = run.reader.visit_range(start, end, |key, value| {
        found = Some((key.to_vec(), value.to_vec()));
        Err(kernel::Error::Corrupt {
            page_no: 0,
            why: "one entry was asked for",
        })
    });
    match (found, outcome) {
        (Some(entry), _) => Ok(Some(entry)),
        (None, Ok(_)) => Ok(None),
        (None, Err(error)) => Err(error.into()),
    }
}

/// One run of a text index in the runs form, read forward once: its posting
/// blocks, and beside them its dictionary, whose entry for each term must
/// state what the blocks hold for it.
struct RunPass {
    no: u64,
    blocks_next: Vec<u8>,
    blocks_end: Option<Vec<u8>>,
    blocks_done: bool,
    block: Vec<crate::index::text::runs::Record>,
    record: usize,
    at: usize,
    last: Option<(Vec<u8>, u64)>,
    dictionary_next: Vec<u8>,
    dictionary_end: Option<Vec<u8>>,
    dictionary_done: bool,
    entries: std::collections::VecDeque<(Vec<u8>, u64, u64)>,
    bytes: u64,
    /// The term whose postings are being counted, with `(positive, over)`.
    counting: Option<(Vec<u8>, u64, u64)>,
}
impl RunPass {
    fn new(id: IndexId, no: u64) -> Self {
        use crate::index::text::runs::raw;
        let blocks = raw::blocks_prefix(id, no);
        let dictionary = raw::dictionary_prefix(id, no);
        Self {
            no,
            blocks_end: prefix_end(&blocks),
            blocks_next: blocks,
            blocks_done: false,
            block: Vec::new(),
            record: 0,
            at: 0,
            last: None,
            dictionary_end: prefix_end(&dictionary),
            dictionary_next: dictionary,
            dictionary_done: false,
            entries: Default::default(),
            bytes: 0,
            counting: None,
        }
    }
    /// The posting this run stands on.
    fn head<F: FnMut(&VerificationIssue)>(
        &mut self,
        run: &mut Run<F>,
        i: &IndexInfo,
    ) -> Result<Option<(&[u8], u64, u32)>> {
        use crate::index::text::runs::raw;
        loop {
            while self.record < self.block.len() && self.at >= self.block[self.record].1.len() {
                self.record += 1;
                self.at = 0;
            }
            if self.record < self.block.len() {
                break;
            }
            if self.blocks_done {
                return Ok(None);
            }
            let end = self.blocks_end.clone();
            let Some((key, value)) = first_entry(run, &self.blocks_next, end.as_deref())? else {
                self.blocks_done = true;
                return Ok(None);
            };
            self.bytes += (key.len() + value.len()) as u64;
            self.blocks_next = key.clone();
            self.blocks_next.push(0);
            self.block.clear();
            self.record = 0;
            self.at = 0;
            let block = match raw::decode_block(&value) {
                Ok(block) => block,
                Err(_) => {
                    malformed(run, IssueClass::Derived, &key, Some(i.id), None, "text run block is malformed")?;
                    continue;
                }
            };
            // The key names the block's first posting, and the postings
            // ascend by `(term, row)` within the block and from the block
            // before it.
            let mut ordered = block.first().is_some_and(|(term, postings)| {
                postings.first().is_some_and(|(row, _)| raw::block_key(i.id, self.no, term, *row) == key)
            });
            let mut last = self.last.take();
            for (term, postings) in &block {
                ordered &= !postings.is_empty();
                for (row, _) in postings {
                    ordered &= last
                        .as_ref()
                        .is_none_or(|(t, r)| (t.as_slice(), *r) < (term.as_slice(), *row));
                    last = Some((term.clone(), *row));
                }
            }
            self.last = last;
            if !ordered {
                malformed(run, IssueClass::Derived, &key, Some(i.id), None, "text run block key or order is malformed")?;
                continue;
            }
            self.block = block;
        }
        let (term, postings) = &self.block[self.record];
        let (row, v) = postings[self.at];
        Ok(Some((term.as_slice(), row, v)))
    }
    /// The next dictionary entry of this run.
    fn entry<F: FnMut(&VerificationIssue)>(
        &mut self,
        run: &mut Run<F>,
        i: &IndexInfo,
    ) -> Result<Option<(Vec<u8>, u64, u64)>> {
        use crate::index::text::runs::raw;
        while self.entries.is_empty() && !self.dictionary_done {
            let end = self.dictionary_end.clone();
            let Some((key, value)) = first_entry(run, &self.dictionary_next, end.as_deref())? else {
                self.dictionary_done = true;
                break;
            };
            self.bytes += (key.len() + value.len()) as u64;
            self.dictionary_next = key.clone();
            self.dictionary_next.push(0);
            match raw::decode_dictionary(&value) {
                Ok(entries)
                    if entries
                        .first()
                        .is_some_and(|(term, _, _)| raw::dictionary_key(i.id, self.no, term) == key) =>
                {
                    self.entries.extend(entries)
                }
                _ => malformed(run, IssueClass::Derived, &key, Some(i.id), None, "text run dictionary block is malformed")?,
            }
        }
        Ok(self.entries.pop_front())
    }
    /// The term this run was counting is complete: its dictionary entry must
    /// say the same.
    fn close_term<F: FnMut(&VerificationIssue)>(&mut self, run: &mut Run<F>, i: &IndexInfo) -> Result<()> {
        use crate::index::text::runs::raw;
        let Some((term, positive, over)) = self.counting.take() else {
            return Ok(());
        };
        let key = raw::dictionary_key(i.id, self.no, &term);
        let stated = self.entry(run, i)?;
        let encode = |term: &[u8], positive: u64, over: u64| {
            let mut bytes = term.to_vec();
            bytes.push(0);
            bytes.extend(positive.to_be_bytes());
            bytes.extend(over.to_be_bytes());
            bytes
        };
        let actual = stated.map(|(term, positive, over)| encode(&term, positive, over));
        run.mismatch(
            IssueClass::Derived,
            &key,
            Some(i.id),
            None,
            actual.as_deref(),
            Some(&encode(&term, positive, over)),
            "text run dictionary entry against the run's postings",
        )
    }
    /// Count the posting stood on into its term, and move past it.
    fn take<F: FnMut(&VerificationIssue)>(&mut self, run: &mut Run<F>, i: &IndexInfo, term: &[u8], v: u32) -> Result<()> {
        if self.counting.as_ref().is_some_and(|(counted, _, _)| counted.as_slice() != term) {
            self.close_term(run, i)?;
        }
        let (_, positive, over) = self.counting.get_or_insert_with(|| (term.to_vec(), 0, 0));
        *positive += u64::from(v >> 1 != 0);
        *over += u64::from(v & 1);
        self.at += 1;
        Ok(())
    }
}

/// A text index in the runs form, from the index side.
///
/// A reader's answer for `(term, row)` is the NEWEST posting any source
/// holds for it: the runs of the manifest, oldest first, then the pending
/// entries. This pass reads every source forward once, side by side, and for
/// every `(term, row)`:
///
/// * the newest posting, when it is not a tombstone, must be what the row's
///   own text gives for the term;
/// * each posting's carry flag must say whether the next older posting of
///   the same `(term, row)` was live, which is what makes the document
///   frequencies sum right;
/// * each run's dictionary must state, per term, the counts of that run's
///   postings;
/// * every term of a run must be in the word list or the recent words, or a
///   typo-tolerant search would not find it.
///
/// The live postings are counted, and the pass over the rows counted the
/// `(row, term)` pairs the rows hold. Every live posting matched a row, so
/// equal counts mean none is missing. Unequal counts are reported for the
/// index as a whole: this pass cannot name the missing posting.
///
/// Memory: one block and one dictionary block per run, the pending entries
/// and the recent words, all of which have fixed limits.
fn verify_text_runs<F: FnMut(&VerificationIssue)>(run: &mut Run<F>, i: &IndexInfo) -> Result<()> {
    use crate::index::text::runs::raw;
    let manifest_key = raw::manifest_key(i.id);
    let Some(stored) = run.read(&manifest_key)? else {
        return Ok(());
    };
    let Ok(manifest) = raw::decode_manifest(&stored) else {
        return malformed(run, IssueClass::Derived, &manifest_key, Some(i.id), None, "text run manifest is malformed");
    };

    // The pending entries: `(term, row, v)`, and their size.
    let mut pending: Vec<(Vec<u8>, u64, u32)> = Vec::new();
    let mut pending_bytes = 0u64;
    let source = run.reader.clone();
    let end = prefix_end(&manifest_key);
    visit(&source, &manifest_key, end.as_deref(), |key, value| {
        if key == manifest_key.as_slice() {
            return Ok(());
        }
        run.row(true)?;
        pending_bytes += (key.len() + value.len()) as u64;
        match (raw::pending_row(i.id, key), raw::decode_pending(value)) {
            (Ok(row), Ok(terms)) => {
                pending.extend(terms.into_iter().map(|(term, v)| (term.into_bytes(), row, v)));
                Ok(())
            }
            _ => malformed(run, IssueClass::Derived, key, Some(i.id), None, "text pending entry is malformed"),
        }
    })?;
    pending.sort_unstable();
    run.mismatch(
        IssueClass::Derived,
        &manifest_key,
        Some(i.id),
        None,
        Some(&manifest.pending_bytes.to_be_bytes()),
        Some(&pending_bytes.to_be_bytes()),
        "text pending byte count",
    )?;

    // Run 0: the word list (checked for shape here, read by key below) and
    // the recent words (held in memory, as a reader holds them).
    let mut recent: Vec<Vec<u8>> = Vec::new();
    let zero = raw::run_prefix(i.id, 0);
    let end = prefix_end(&zero);
    visit(&source, &zero, end.as_deref(), |key, value| {
        run.row(true)?;
        let good = match key.get(zero.len()) {
            Some(&raw::WORDS) => key.last() == Some(&0) && key.len() > zero.len() + 1 && value.is_empty(),
            Some(&raw::RECENT) => match raw::decode_words(value) {
                Ok(words) => {
                    recent.extend(words);
                    true
                }
                Err(_) => false,
            },
            _ => false,
        };
        if good {
            Ok(())
        } else {
            malformed(run, IssueClass::Derived, key, Some(i.id), None, "text word list entry is malformed")
        }
    })?;
    recent.sort_unstable();

    let live = raw::live_runs(&manifest);
    let mut passes: Vec<RunPass> = live.iter().map(|(no, _)| RunPass::new(i.id, *no)).collect();
    let mut at_pending = 0usize;
    let mut found = 0u64;
    let mut term: Vec<u8> = Vec::new();
    let mut listed: Option<Vec<u8>> = None;
    loop {
        // The lowest `(term, row)` any source stands on.
        let mut lowest: Option<u64> = None;
        let mut any = false;
        for pass in passes.iter_mut() {
            if let Some((t, row, _)) = pass.head(run, i)? {
                if !any || (t, row) < (term.as_slice(), lowest.unwrap_or(u64::MAX)) {
                    term.clear();
                    term.extend_from_slice(t);
                    lowest = Some(row);
                    any = true;
                }
            }
        }
        let mut in_run = any;
        if let Some((t, row, _)) = pending.get(at_pending) {
            if !any || (t.as_slice(), *row) < (term.as_slice(), lowest.unwrap_or(u64::MAX)) {
                term.clear();
                term.extend_from_slice(t);
                lowest = Some(*row);
                any = true;
                in_run = false;
            }
        }
        let Some(row) = lowest.filter(|_| any) else {
            break;
        };
        run.row(true)?;
        // Oldest source first. `live_before` is whether the newest posting
        // older than the one looked at is a live one.
        let mut live_before = false;
        let mut newest = 0u32;
        for pass in passes.iter_mut() {
            let v = match pass.head(run, i)? {
                Some((t, r, v)) if t == term.as_slice() && r == row => v,
                _ => continue,
            };
            in_run = true;
            run.mismatch(
                IssueClass::Derived,
                &raw::block_key(i.id, pass.no, &term, row),
                Some(i.id),
                Some(EntityId { collection: i.collection, sequence: row }),
                Some(&[(v & 1) as u8]),
                Some(&[u8::from(live_before)]),
                "text posting carry flag",
            )?;
            pass.take(run, i, &term, v)?;
            live_before = v >> 1 != 0;
            newest = v >> 1;
        }
        if let Some((t, r, v)) = pending.get(at_pending) {
            if t.as_slice() == term.as_slice() && *r == row {
                let mut key = manifest_key.clone();
                key.extend(ordered(row));
                run.mismatch(
                    IssueClass::Derived,
                    &key,
                    Some(i.id),
                    Some(EntityId { collection: i.collection, sequence: row }),
                    Some(&[(v & 1) as u8]),
                    Some(&[u8::from(live_before)]),
                    "text posting carry flag",
                )?;
                newest = v >> 1;
                at_pending += 1;
            }
        }
        // A term of a run must be reachable by a walk over the words.
        if in_run && listed.as_deref() != Some(term.as_slice()) {
            listed = Some(term.clone());
            if recent.binary_search(&term).is_err() {
                let key = raw::words_key(i.id, &term);
                let actual = run.read(&key)?;
                run.mismatch(
                    IssueClass::Derived,
                    &key,
                    Some(i.id),
                    None,
                    actual.as_deref(),
                    Some(&[]),
                    "text word list lacks a term of a run",
                )?;
            }
        }
        if newest == 0 {
            continue;
        }
        found += 1;
        let Ok(text) = std::str::from_utf8(&term) else {
            malformed(run, IssueClass::Derived, &raw::words_key(i.id, &term), Some(i.id), None, "text run term is not UTF-8")?;
            continue;
        };
        if let Some((id, l, source_row)) = primary_field(run, i, row)? {
            let expected = match field(&l, &source_row, &i.field)? {
                crate::dense_v3::FieldValue::Inline(Value::String(s)) => {
                    crate::index::text::analyze_value(i, &s)?.terms.get(text).copied()
                }
                _ => None,
            };
            let mut key = crate::index::text::index_prefix(crate::index::text::POSTING, i.id);
            key.extend_from_slice(&term);
            key.push(0);
            key.extend(ordered(row));
            run.mismatch(
                IssueClass::Derived,
                &key,
                Some(i.id),
                Some(id),
                Some(&newest.to_be_bytes()),
                expected.as_ref().map(|n| n.to_be_bytes()).as_ref().map(|b| b.as_slice()),
                "extra/mismatched text posting",
            )?;
        }
    }
    // Each run: its last term, no dictionary entry beyond its postings, and
    // the size the manifest states.
    for (pass, (no, bytes)) in passes.iter_mut().zip(&live) {
        pass.close_term(run, i)?;
        if let Some((extra, _, _)) = pass.entry(run, i)? {
            malformed(
                run,
                IssueClass::Derived,
                &raw::dictionary_key(i.id, *no, &extra),
                Some(i.id),
                None,
                "text run dictionary has a term the run has no posting for",
            )?;
            while pass.entry(run, i)?.is_some() {}
        }
        run.mismatch(
            IssueClass::Derived,
            &raw::run_prefix(i.id, *no),
            Some(i.id),
            None,
            Some(&bytes.to_be_bytes()),
            Some(&pass.bytes.to_be_bytes()),
            "text run size in the manifest",
        )?;
    }
    // Runs no reader reads (a merge's output so far, retired runs being
    // deleted): what is there must decode.
    let others = raw::other_runs(&manifest);
    for no in &others {
        let prefix = raw::run_prefix(i.id, *no);
        let blocks = raw::blocks_prefix(i.id, *no);
        let end = prefix_end(&prefix);
        visit(&source, &prefix, end.as_deref(), |key, value| {
            run.row(true)?;
            let good = if has_prefix(key, &blocks) {
                raw::decode_block(value).is_ok()
            } else {
                raw::decode_dictionary(value).is_ok()
            };
            if good {
                Ok(())
            } else {
                malformed(run, IssueClass::Derived, key, Some(i.id), None, "text run entry is malformed")
            }
        })?;
    }
    // Nothing lies under a run number the manifest does not name.
    let mut known: Vec<u64> = live.iter().map(|(no, _)| *no).chain(others).chain([0]).collect();
    known.sort_unstable();
    known.dedup();
    let all = raw::runs_prefix(i.id);
    let mut from = all.clone();
    for no in &known {
        let prefix = raw::run_prefix(i.id, *no);
        if let Some((key, _)) = first_entry(run, &from, Some(&prefix))? {
            malformed(run, IssueClass::Derived, &key, Some(i.id), None, "text run entry belongs to no run of the manifest")?;
        }
        match prefix_end(&prefix) {
            Some(next) => from = next,
            None => return Ok(()),
        }
    }
    let end = prefix_end(&all);
    if let Some((key, _)) = first_entry(run, &from, end.as_deref())? {
        malformed(run, IssueClass::Derived, &key, Some(i.id), None, "text run entry belongs to no run of the manifest")?;
    }
    let expected = run.text_expected.get(&i.id.0).copied().unwrap_or(0);
    run.mismatch(
        IssueClass::Derived,
        &manifest_key,
        Some(i.id),
        None,
        Some(&found.to_be_bytes()),
        Some(&expected.to_be_bytes()),
        "text postings in the index against the terms the rows hold",
    )
}

fn verify_text_actual<F: FnMut(&VerificationIssue)>(run: &mut Run<F>, i: &IndexInfo) -> Result<()> {
    if run.text_runs(i)? {
        verify_text_runs(run, i)?;
    }
    let p = crate::index::text::index_prefix(crate::index::text::POSTING, i.id);
    let end = prefix_end(&p);
    let source = run.reader.clone();
    let segments = index_has_segments(run, i)?;
    let mut term = String::new();
    let finish = |run: &mut Run<F>, term: &str| -> Result<()> {
        if term.is_empty() {
            return Ok(());
        }
        // Counted across both tiers: head rows that are not tombstones, plus
        // packed postings no head row overrides.
        let df = merged_df(run, i, term)?;
        let key = crate::index::text::term_stats_key(i.id, term);
        let actual = run.read(&key)?;
        // A term whose last live posting is gone has no statistic at all:
        // the head rows left behind are tombstones, which are not postings.
        let expected = (df != 0).then(|| df.to_be_bytes());
        run.mismatch(
            IssueClass::Derived,
            &key,
            Some(i.id),
            None,
            actual.as_deref(),
            expected.as_ref().map(|b| b.as_slice()),
            "text document frequency",
        )
    };
    visit(&source, &p, end.as_deref(), |key, value| {
        run.row(true)?;
        let tail = &key[p.len()..];
        let Some(zero) = tail.iter().position(|b| *b == 0) else {
            malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text posting term terminator is malformed",
            )?;
            return Ok(());
        };
        let Ok(t) = std::str::from_utf8(&tail[..zero]) else {
            malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text posting term is not UTF-8",
            )?;
            return Ok(());
        };
        let mut at = p.len() + zero + 1;
        let seq = match read_ordered(key, &mut at) {
            Ok(seq) if at == key.len() => seq,
            _ => {
                malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text posting identity is malformed",
                )?;
                return Ok(());
            }
        };
        // `tf = 0` is the tombstone a delete or an update writes when the
        // posting it retires is packed inside a segment. It is a posting-shaped
        // statement that there is NO posting, and it exists only where the
        // packed tier does.
        let frequency = match crate::index::text::decode_u32(value, "text posting") {
            Ok(frequency) if frequency != 0 || segments => frequency,
            _ => {
                malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    Some(EntityId {
                        collection: i.collection,
                        sequence: seq,
                    }),
                    "text posting frequency is malformed",
                )?;
                return Ok(());
            }
        };
        if t != term {
            finish(run, &term)?;
            term = t.into();
        }
        if frequency == 0 {
            // A tombstone asserts that there is NO posting here. It outlives
            // the document it retired, so it must not be read as a derived
            // entry pointing at a primary row. The expected-side pass is what
            // catches a tombstone over text that does still contain the term.
            return Ok(());
        }
        if let Some((id, l, row)) = primary_field(run, i, seq)? {
            let expected = match field(&l, &row, &i.field)? {
                crate::dense_v3::FieldValue::Inline(Value::String(s)) => {
                    crate::index::text::analyze_value(i, &s)?
                        .terms
                        .get(t)
                        .copied()
                }
                _ => None,
            };
            run.mismatch(
                IssueClass::Derived,
                key,
                Some(i.id),
                Some(id),
                Some(value),
                expected
                    .as_ref()
                    .map(|n| n.to_be_bytes())
                    .as_ref()
                    .map(|b| b.as_slice()),
                "extra/mismatched text posting",
            )?;
        }
        Ok(())
    })?;
    finish(run, &term)?;
    verify_text_segments(run, i)?;

    // The posting pass finds missing/mismatched statistics. This independent
    // statistics pass also finds a checksum-valid statistic with no postings.
    let stats = crate::index::text::index_prefix(crate::index::text::TERM_STATS, i.id);
    let stats_end = prefix_end(&stats);
    let source = run.reader.clone();
    visit(&source, &stats, stats_end.as_deref(), |key, value| {
        run.row(true)?;
        let tail = &key[stats.len()..];
        if tail.last() != Some(&0) {
            malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text term-stat key is malformed",
            )?;
            return Ok(());
        }
        let Ok(term) = std::str::from_utf8(&tail[..tail.len() - 1]) else {
            malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text term-stat term is not UTF-8",
            )?;
            return Ok(());
        };
        let stored = match crate::index::text::decode_count(value, "text term-stat value") {
            Ok(stored) => stored,
            Err(_) => {
                malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text term-stat value is malformed",
                )?;
                return Ok(());
            }
        };
        if stored == 0 {
            malformed(
                run,
                IssueClass::Derived,
                key,
                Some(i.id),
                None,
                "text document frequency is zero",
            )?;
            return Ok(());
        }
        let count = merged_df(run, i, term)?;
        run.mismatch(
            IssueClass::Derived,
            key,
            Some(i.id),
            None,
            Some(value),
            Some(&count.to_be_bytes()),
            "orphan/mismatched text term statistics",
        )?;
        Ok(())
    })?;
    let p = crate::index::text::index_prefix(crate::index::text::NORM, i.id);
    let end = prefix_end(&p);
    let source = run.reader.clone();
    let packed_norms = index_has_norm_blocks(run, i)?;
    let (mut documents, mut tokens) = (0u64, 0u64);
    visit(&source, &p, end.as_deref(), |key, value| {
        run.row(true)?;
        let mut at = p.len();
        let seq = match read_ordered(key, &mut at) {
            Ok(seq) if at == key.len() => seq,
            _ => {
                malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    None,
                    "text norm key is malformed",
                )?;
                return Ok(());
            }
        };
        // The EMPTY value is the norm tombstone: a norm-shaped statement that
        // this document is NOT in the index, written when a delete retires a
        // length that is packed inside a block it cannot cheaply rewrite. Like
        // the `tf = 0` posting tombstone it outlives the document it retired,
        // so it is neither counted into the corpus nor read as a derived entry
        // pointing at a primary row. It exists only where a block does.
        if value.is_empty() && packed_norms {
            return Ok(());
        }
        let len = match crate::index::text::decode_u32(value, "text norm") {
            Ok(len) => len,
            Err(_) => {
                malformed(
                    run,
                    IssueClass::Derived,
                    key,
                    Some(i.id),
                    Some(EntityId {
                        collection: i.collection,
                        sequence: seq,
                    }),
                    "text norm value is malformed",
                )?;
                return Ok(());
            }
        };
        documents += 1;
        tokens = tokens
            .checked_add(len.into())
            .ok_or_else(|| corrupt("text corpus tokens"))?;
        if let Some((id, l, row)) = primary_field(run, i, seq)? {
            let expected = match field(&l, &row, &i.field)? {
                crate::dense_v3::FieldValue::Inline(Value::String(s)) => {
                    Some(crate::index::text::analyze_value(i, &s)?.length)
                }
                _ => None,
            };
            run.mismatch(
                IssueClass::Derived,
                key,
                Some(i.id),
                Some(id),
                Some(value),
                expected
                    .as_ref()
                    .map(|n| n.to_be_bytes())
                    .as_ref()
                    .map(|b| b.as_slice()),
                "extra/mismatched text norm",
            )?;
        }
        Ok(())
    })?;
    let (block_documents, block_tokens) = verify_text_norm_blocks(run, i)?;
    documents = documents
        .checked_add(block_documents)
        .ok_or_else(|| corrupt("text corpus documents"))?;
    tokens = tokens
        .checked_add(block_tokens)
        .ok_or_else(|| corrupt("text corpus tokens"))?;
    let key = crate::index::text::corpus_key(i.id);
    let actual = run.entry(&crate::supportive::schema::corpus_key(i.id.0), &key)?;
    let mut expected = [0; 16];
    expected[..8].copy_from_slice(&documents.to_be_bytes());
    expected[8..].copy_from_slice(&tokens.to_be_bytes());
    if let Some(bytes) = actual.as_deref() {
        if crate::index::text::decode_corpus(bytes).is_err() {
            malformed(
                run,
                IssueClass::Derived,
                &key,
                Some(i.id),
                None,
                "text corpus statistics are malformed",
            )?;
            return Ok(());
        }
    }
    run.mismatch(
        IssueClass::Derived,
        &key,
        Some(i.id),
        None,
        actual.as_deref(),
        Some(&expected),
        "text corpus statistics",
    )?;
    Ok(())
}

/// The edge-id allocator: its three replicas when the file declares
/// `EDGE_ID_FEATURE`, and no `0x09` key at all when it does not. Returns the
/// allocator's `next` -- every id-bearing edge must sit below it -- or `None`
/// when the file carries no id-bearing edge.
fn verify_edge_id_allocator<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    enabled: bool,
) -> Result<Option<u64>> {
    let tag = crate::index::graph::EDGE_ID_ALLOCATOR;
    if !enabled {
        let source = run.reader.clone();
        let mut present = false;
        visit(&source, &[tag], Some(&tag_end(tag)), |_, _| {
            present = true;
            Ok(())
        })?;
        if present {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Mismatch,
                key: vec![tag],
                index: None,
                entity: None,
                message: "graph edge-id allocator exists without the edge identity feature".into(),
            })?;
        }
        return Ok(None);
    }
    if run.sup.is_some() {
        let bytes = run
            .entry(&crate::supportive::schema::edge_id_key(), &[])?
            .ok_or_else(|| corrupt("edge identity declared without its NEXT allocator"))?;
        let next = u64::from_be_bytes(bytes.try_into().map_err(|_| corrupt("edge-id NEXT"))?);
        return Ok(Some(next));
    }
    let next = crate::index::graph::read_edge_id_allocator(|k| run.read(k))?;
    for copy in 0..3u8 {
        let key = crate::index::graph::edge_id_allocator_key(copy);
        match run.read(&key)? {
            None => run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Missing,
                key,
                index: None,
                entity: None,
                message: "graph edge-id allocator replica missing".into(),
            })?,
            Some(bytes) => match crate::index::graph::decode_edge_id_allocator(&bytes) {
                Ok(candidate) if candidate == next => {}
                Ok(_) => return Err(corrupt("conflicting graph edge-id allocator replicas")),
                Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                Err(_) => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Malformed,
                    key,
                    index: None,
                    entity: None,
                    message: "graph edge-id allocator replica damaged".into(),
                })?,
            },
        }
    }
    Ok(Some(next))
}

/// Whether one edge key's id segment is allowed: always for the implicit id
/// 0; for an explicit id only in a file that declares the bit and only below
/// the allocator. A refused key is reported as malformed and not followed.
fn edge_id_admitted<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    key: &[u8],
    id: u64,
    next: Option<u64>,
    class: IssueClass,
) -> Result<bool> {
    if id == crate::index::graph::IMPLICIT_EDGE_ID {
        return Ok(true);
    }
    let message = match next {
        None => "graph edge key carries an id segment without the edge identity feature",
        Some(next) if id >= next => "graph edge id is not below the edge-id allocator",
        Some(_) => return Ok(true),
    };
    run.issue(VerificationIssue {
        class,
        kind: IssueKind::Malformed,
        key: key.to_vec(),
        index: None,
        entity: None,
        message: message.into(),
    })?;
    Ok(false)
}

/// The graph family, and the ENDPOINT SETS derived from it.
///
/// Law 5: the endpoint keyspace is compared against an INDEPENDENT walk of
/// the authoritative primary edges -- the set of
/// `(context, type, direction, entity)` this function derives here, from the
/// edges, exactly as `endpoints.rs` claims the write path maintains it. A key
/// the edges do not justify is an `Extra` finding; an edge with no key is a
/// `Missing` one. Neither is read back from the engine's own second reading
/// of the keyspace.
fn verify_graph<F: FnMut(&VerificationIssue)>(
    run: &mut Run<F>,
    enabled: bool,
    endpoints_enabled: bool,
    edge_ids_enabled: bool,
) -> Result<()> {
    // The edge-id allocator (`0x09`): absent without the bit; with it, three
    // agreeing replicas, and every id-bearing edge key below it.
    let edge_id_next = verify_edge_id_allocator(run, edge_ids_enabled)?;
    if !endpoints_enabled {
        let source = run.reader.clone();
        let tag = crate::index::graph::endpoints::ENDPOINT_ENTRY;
        let mut present = false;
        visit(&source, &[tag], Some(&tag_end(tag)), |_, _| {
            present = true;
            Ok(())
        })?;
        if present {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Mismatch,
                key: vec![tag],
                index: None,
                entity: None,
                message: "graph endpoint keys exist without the endpoint feature".into(),
            })?;
        }
    }
    let graph_header = if !enabled {
        for tag in [
            crate::index::graph::GRAPH_HEADER,
            crate::index::graph::NAME_DESCRIPTOR,
            crate::index::graph::NAME_LOOKUP,
            crate::index::graph::PRIMARY_EDGE,
            crate::index::graph::REVERSE_EDGE,
        ] {
            let source = run.reader.clone();
            let mut present = false;
            visit(&source, &[tag], Some(&tag_end(tag)), |_, _| {
                present = true;
                Ok(())
            })?;
            if present {
                run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Mismatch,
                    key: vec![tag],
                    index: None,
                    entity: None,
                    message: "graph rows exist without graph feature".into(),
                })?;
            }
        }
        None
    } else if let Some(sup) = run.sup.clone() {
        let source = run.reader.clone();
        Some(
            super::register_catalog::read_graph(&*source, &sup)?
                .ok_or_else(|| corrupt("graph feature without GRPH"))?,
        )
    } else {
        let header = crate::index::graph::read_graph_header(|k| run.read(k))?;
        for copy in 0..3u8 {
            let key = crate::index::graph::graph_header_key(copy);
            match run.read(&key)? {
                None => run.issue(VerificationIssue {
                    class: IssueClass::Catalog,
                    kind: IssueKind::Missing,
                    key,
                    index: None,
                    entity: None,
                    message: "graph header replica missing".into(),
                })?,
                Some(bytes) => match crate::index::graph::decode_graph_header(&bytes) {
                    Ok(candidate) if candidate == header => {}
                    Ok(_) => return Err(corrupt("conflicting graph header replicas")),
                    Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                    Err(_) => run.issue(VerificationIssue {
                        class: IssueClass::Catalog,
                        kind: IssueKind::Malformed,
                        key,
                        index: None,
                        entity: None,
                        message: "graph header replica damaged".into(),
                    })?,
                },
            }
        }
        let source = run.reader.clone();
        let mut counts = [0u32; 2];
        visit(
            &source,
            &[crate::index::graph::NAME_LOOKUP],
            Some(&tag_end(crate::index::graph::NAME_LOOKUP)),
            |key, value| {
                run.row(true)?;
                if key.len() < 3 || key[1] > 1 {
                    return Err(corrupt("graph lookup key"));
                }
                let name = std::str::from_utf8(&key[2..]).map_err(corrupt)?;
                let mut at = 0;
                let id = read_ordered(value, &mut at)?;
                if at != value.len() || id == 0 {
                    return Err(corrupt("graph lookup identity"));
                }
                let next = if key[1] == 0 {
                    header.next_type
                } else {
                    header.next_context
                };
                if id >= next {
                    return Err(corrupt("graph lookup identity exceeds allocator"));
                }
                let descriptor = crate::index::graph::read_name(|k| run.read(k), key[1], id)?;
                if descriptor.name != name {
                    return Err(corrupt("graph lookup/descriptor mismatch"));
                }
                for copy in 0..3u8 {
                    let replica = crate::index::graph::name_descriptor_key(key[1], copy, id);
                    match run.read(&replica)? {
                        None => run.issue(VerificationIssue {
                            class: IssueClass::Catalog,
                            kind: IssueKind::Missing,
                            key: replica,
                            index: None,
                            entity: None,
                            message: "graph name descriptor replica missing".into(),
                        })?,
                        Some(bytes) => match crate::index::graph::decode_name(&bytes) {
                            Ok(candidate) if candidate == descriptor => {}
                            Ok(_) => return Err(corrupt("conflicting graph name replicas")),
                            Err(Error::Unsupported(message)) => {
                                return Err(Error::Unsupported(message))
                            }
                            Err(_) => run.issue(VerificationIssue {
                                class: IssueClass::Catalog,
                                kind: IssueKind::Malformed,
                                key: replica,
                                index: None,
                                entity: None,
                                message: "graph name descriptor replica damaged".into(),
                            })?,
                        },
                    }
                }
                counts[key[1] as usize] = counts[key[1] as usize]
                    .checked_add(1)
                    .ok_or_else(|| corrupt("graph name count overflow"))?;
                Ok(())
            },
        )?;
        if counts != [header.type_count, header.context_count] {
            run.issue(VerificationIssue {
                class: IssueClass::Catalog,
                kind: IssueKind::Mismatch,
                key: vec![crate::index::graph::GRAPH_HEADER],
                index: None,
                entity: None,
                message: "graph header name counts disagree with lookups".into(),
            })?;
        }
        let source = run.reader.clone();
        visit(
            &source,
            &[crate::index::graph::NAME_DESCRIPTOR],
            Some(&tag_end(crate::index::graph::NAME_DESCRIPTOR)),
            |key, value| {
                run.row(true)?;
                if key.len() < 4 || key[1] > 1 || key[2] > 2 {
                    return Err(corrupt("graph name descriptor key"));
                }
                let mut at = 3;
                let id = read_ordered(key, &mut at)?;
                if at != key.len() || id == 0 {
                    return Err(corrupt("graph name descriptor identity"));
                }
                let next = if key[1] == 0 {
                    header.next_type
                } else {
                    header.next_context
                };
                if id >= next {
                    return Err(corrupt("graph descriptor identity exceeds allocator"));
                }
                let name = match crate::index::graph::decode_name(value) {
                    Ok(name) => name,
                    Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
                    Err(_) => {
                        run.issue(VerificationIssue {
                            class: IssueClass::Catalog,
                            kind: IssueKind::Malformed,
                            key: key.to_vec(),
                            index: None,
                            entity: None,
                            message: "graph name descriptor replica damaged".into(),
                        })?;
                        return Ok(());
                    }
                };
                if name.kind != key[1] || name.id != id {
                    return Err(corrupt("graph name descriptor key/value identity"));
                }
                let lookup = crate::index::graph::name_lookup_key(name.kind, &name.name);
                let expected = ordered(id);
                let actual = run.read(&lookup)?;
                run.mismatch(
                    IssueClass::Catalog,
                    &lookup,
                    None,
                    None,
                    actual.as_deref(),
                    Some(&expected),
                    "orphan graph name descriptor",
                )?;
                Ok(())
            },
        )?;
        Some(header)
    };
    let mut derived: BTreeSet<Vec<u8>> = BTreeSet::new();
    let p = [crate::index::graph::PRIMARY_EDGE];
    let source = run.reader.clone();
    visit(&source, &p, Some(&tag_end(p[0])), |key, value| {
        run.row(false)?;
        let (edge, id) = match crate::index::graph::parse_edge(key, p[0]) {
            Ok(edge) => edge,
            Err(_) => {
                run.issue(VerificationIssue {
                    class: IssueClass::Primary,
                    kind: IssueKind::Malformed,
                    key: key.to_vec(),
                    index: None,
                    entity: None,
                    message: "authoritative graph edge key is malformed".into(),
                })?;
                return Ok(());
            }
        };
        if let Some(header) = graph_header {
            if edge.edge_type.0 >= header.next_type
                || (edge.context.0 != 0 && edge.context.0 >= header.next_context)
            {
                return Err(corrupt("graph edge identity exceeds name allocator"));
            }
        }
        if !edge_id_admitted(run, key, id, edge_id_next, IssueClass::Primary)? {
            return Ok(());
        }
        match crate::index::graph::decode_properties(value) {
            Ok(_) => {}
            Err(Error::Unsupported(message)) => return Err(Error::Unsupported(message)),
            Err(_) => run.issue(VerificationIssue {
                class: IssueClass::Primary,
                kind: IssueKind::Malformed,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "authoritative graph edge properties are malformed".into(),
            })?,
        }
        for id in [edge.source, edge.destination] {
            let k = row_key(id);
            if run.read(&k)?.is_none() {
                run.issue(VerificationIssue {
                    class: IssueClass::Primary,
                    kind: IssueKind::Missing,
                    key: k,
                    index: None,
                    entity: Some(id),
                    message: "graph edge endpoint row missing".into(),
                })?;
            }
        }
        let reverse =
            crate::index::graph::edge_key_id(crate::index::graph::REVERSE_EDGE, edge, id);
        let actual = run.read(&reverse)?;
        run.mismatch(
            IssueClass::Derived,
            &reverse,
            None,
            None,
            actual.as_deref(),
            Some(&[]),
            "graph reverse marker missing",
        )?;
        if endpoints_enabled {
            for (dir, entity) in crate::index::graph::endpoints::ends(edge) {
                derived.insert(crate::index::graph::endpoints::endpoint_key(
                    edge.context,
                    edge.edge_type,
                    dir,
                    entity,
                ));
            }
        }
        Ok(())
    })?;
    let p = [crate::index::graph::REVERSE_EDGE];
    let source = run.reader.clone();
    visit(&source, &p, Some(&tag_end(p[0])), |key, value| {
        run.row(true)?;
        let (edge, id) = match crate::index::graph::parse_edge(key, p[0]) {
            Ok(edge) => edge,
            Err(_) => {
                run.issue(VerificationIssue {
                    class: IssueClass::Derived,
                    kind: IssueKind::Malformed,
                    key: key.to_vec(),
                    index: None,
                    entity: None,
                    message: "graph reverse key is malformed".into(),
                })?;
                return Ok(());
            }
        };
        if let Some(header) = graph_header {
            if edge.edge_type.0 >= header.next_type
                || (edge.context.0 != 0 && edge.context.0 >= header.next_context)
            {
                return Err(corrupt("graph reverse identity exceeds name allocator"));
            }
        }
        if !edge_id_admitted(run, key, id, edge_id_next, IssueClass::Derived)? {
            return Ok(());
        }
        if !value.is_empty() {
            run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Mismatch,
                key: key.to_vec(),
                index: None,
                entity: None,
                message: "graph reverse marker is nonempty".into(),
            })?;
        }
        let primary =
            crate::index::graph::edge_key_id(crate::index::graph::PRIMARY_EDGE, edge, id);
        if run.read(&primary)?.is_none() {
            run.issue(VerificationIssue {
                class: IssueClass::Primary,
                kind: IssueKind::Missing,
                key: primary,
                index: None,
                entity: None,
                message:
                    "authoritative graph primary edge missing; reverse cannot rebuild properties"
                        .into(),
            })?;
        }
        Ok(())
    })?;
    if endpoints_enabled {
        let tag = crate::index::graph::endpoints::ENDPOINT_ENTRY;
        let source = run.reader.clone();
        let mut stored: BTreeSet<Vec<u8>> = BTreeSet::new();
        visit(&source, &[tag], Some(&tag_end(tag)), |key, value| {
            run.row(true)?;
            if crate::index::graph::endpoints::parse_endpoint_key(key).is_err() {
                run.issue(VerificationIssue {
                    class: IssueClass::Derived,
                    kind: IssueKind::Malformed,
                    key: key.to_vec(),
                    index: None,
                    entity: None,
                    message: "graph endpoint key is malformed".into(),
                })?;
                return Ok(());
            }
            if !value.is_empty() {
                run.issue(VerificationIssue {
                    class: IssueClass::Derived,
                    kind: IssueKind::Mismatch,
                    key: key.to_vec(),
                    index: None,
                    entity: None,
                    message: "graph endpoint key carries a value".into(),
                })?;
            }
            stored.insert(key.to_vec());
            Ok(())
        })?;
        for key in stored.difference(&derived) {
            run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Extra,
                key: key.clone(),
                index: None,
                entity: None,
                message: "graph endpoint key names an entity with no such edge".into(),
            })?;
        }
        for key in derived.difference(&stored) {
            run.issue(VerificationIssue {
                class: IssueClass::Derived,
                kind: IssueKind::Missing,
                key: key.clone(),
                index: None,
                entity: None,
                message: "graph endpoint key missing for an entity that has such an edge".into(),
            })?;
        }
    }
    Ok(())
}
