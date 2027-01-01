//! Том: дерево файлов и операции над ним.
//!
//! Порядок блокировок: дерево, затем атрибуты узла, затем его данные.
//! Чтение и запись содержимого дерево не блокируют, поэтому работа с разными
//! файлами идёт параллельно.

use std::{
    collections::{BTreeMap, HashMap},
    ops::Bound,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use parking_lot::RwLock;

use crate::{
    data::FileData,
    error::{FsError, Result},
    names,
    quota::Quota,
};

pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_ARCHIVE: u32 = 0x20;
const ATTR_NORMAL: u32 = 0x80;

/// Место, которое списывается за каждый файл или каталог. Без этого миллионы
/// пустых файлов занимали бы память, оставаясь невидимыми для лимита.
pub const NODE_COST: u64 = 1024;
/// Максимальная длина метки тома.
pub const MAX_LABEL: usize = 32;

const ROOT: u64 = 1;

/// Текущее время в формате FILETIME: интервалы по 100 нс с 1601 года.
pub fn filetime_now() -> u64 {
    const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    UNIX_EPOCH_AS_FILETIME + (elapsed.as_nanos() / 100) as u64
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub attributes: u32,
    pub created: u64,
    pub accessed: u64,
    pub written: u64,
    pub changed: u64,
    /// Дескриптор безопасности в самодостаточном (self-relative) формате.
    pub security: Arc<[u8]>,
}

impl Meta {
    pub fn new(attributes: u32, security: &[u8]) -> Self {
        let now = filetime_now();
        Self {
            attributes,
            created: now,
            accessed: now,
            written: now,
            changed: now,
            security: security.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeInfo {
    pub id: u64,
    pub attributes: u32,
    pub size: u64,
    pub allocated: u64,
    pub created: u64,
    pub accessed: u64,
    pub written: u64,
    pub changed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// По указанному смещению, файл может вырасти.
    At,
    /// В конец файла, смещение игнорируется.
    Append,
    /// Только в пределах текущего размера (отложенная запись страниц).
    Constrained,
}

/// Файл или каталог. Живёт, пока есть в дереве или открыт хотя бы один
/// дескриптор, как того требует семантика удаления в Windows.
pub struct Node {
    id: u64,
    is_dir: bool,
    quota: Arc<Quota>,
    meta: RwLock<Meta>,
    data: RwLock<FileData>,
}

impl Node {
    fn new(id: u64, is_dir: bool, mut meta: Meta, quota: &Arc<Quota>) -> Result<Arc<Self>> {
        quota.reserve(NODE_COST)?;
        meta.attributes = normalize(meta.attributes, is_dir);
        Ok(Arc::new(Self {
            id,
            is_dir,
            quota: quota.clone(),
            meta: RwLock::new(meta),
            data: RwLock::new(FileData::new(quota.clone())),
        }))
    }

    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    pub fn info(&self) -> NodeInfo {
        let (size, allocated) = {
            let data = self.data.read();
            (data.size(), data.allocated())
        };
        let meta = self.meta.read();
        NodeInfo {
            id: self.id,
            attributes: meta.attributes,
            size,
            allocated,
            created: meta.created,
            accessed: meta.accessed,
            written: meta.written,
            changed: meta.changed,
        }
    }

    pub fn meta(&self) -> Meta {
        self.meta.read().clone()
    }

    pub fn security(&self) -> Arc<[u8]> {
        self.meta.read().security.clone()
    }

    /// Меняет атрибуты. Признак каталога изменить нельзя.
    pub fn update_meta(&self, update: impl FnOnce(&mut Meta)) {
        let mut meta = self.meta.write();
        update(&mut meta);
        meta.attributes = normalize(meta.attributes, self.is_dir);
    }

    pub fn with_data<T>(&self, read: impl FnOnce(&FileData) -> T) -> T {
        read(&self.data.read())
    }

    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.require_file()?;
        let data = self.data.read();
        if offset >= data.size() {
            return Err(FsError::EndOfFile);
        }
        Ok(data.read(offset, buf))
    }

    /// Записывает данные и возвращает число принятых байт.
    pub fn write(&self, offset: u64, bytes: &[u8], mode: WriteMode) -> Result<usize> {
        self.require_file()?;
        let mut data = self.data.write();
        let size = data.size();
        let (offset, bytes) = match mode {
            WriteMode::At => (offset, bytes),
            WriteMode::Append => (size, bytes),
            WriteMode::Constrained => {
                let room = size.saturating_sub(offset).min(bytes.len() as u64) as usize;
                (offset, &bytes[..room])
            }
        };
        data.write(offset, bytes)?;
        Ok(bytes.len())
    }

    pub fn set_size(&self, size: u64) -> Result<()> {
        self.require_file()?;
        self.data.write().set_size(size)
    }

    pub fn set_allocation(&self, bytes: u64) -> Result<()> {
        self.require_file()?;
        self.data.write().set_allocation(bytes)
    }

    pub fn trim(&self) {
        self.data.write().trim();
    }

    /// Очищает файл при открытии с перезаписью.
    pub fn overwrite(&self, attributes: u32, replace: bool, allocation: u64) -> Result<()> {
        self.require_file()?;
        {
            let mut data = self.data.write();
            data.set_size(0)?;
            data.set_allocation(allocation)?;
        }
        let now = filetime_now();
        self.update_meta(|meta| {
            let kept = if replace { 0 } else { meta.attributes };
            meta.attributes = kept | attributes | ATTR_ARCHIVE;
            meta.accessed = now;
            meta.written = now;
            meta.changed = now;
        });
        Ok(())
    }

    fn touch(&self) {
        let now = filetime_now();
        let mut meta = self.meta.write();
        meta.written = now;
        meta.changed = now;
    }

    fn require_file(&self) -> Result<()> {
        if self.is_dir {
            return Err(FsError::IsADirectory);
        }
        Ok(())
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.quota.release(NODE_COST);
    }
}

fn normalize(attributes: u32, is_dir: bool) -> u32 {
    let plain = attributes & !(ATTR_NORMAL | ATTR_DIRECTORY);
    if is_dir {
        plain | ATTR_DIRECTORY
    } else {
        plain
    }
}

struct Entry {
    parent: u64,
    name: Vec<u16>,
    /// Ключ: имя без учёта регистра.
    children: BTreeMap<Vec<u16>, u64>,
    node: Arc<Node>,
}

struct Namespace {
    entries: HashMap<u64, Entry>,
}

impl Namespace {
    fn get(&self, id: u64) -> Result<&Entry> {
        self.entries.get(&id).ok_or(FsError::NotFound)
    }

    fn get_mut(&mut self, id: u64) -> Result<&mut Entry> {
        self.entries.get_mut(&id).ok_or(FsError::NotFound)
    }

    /// Находит каталог по цепочке имён.
    fn walk(&self, dirs: &[&[u16]]) -> Result<u64> {
        let mut current = ROOT;
        for name in dirs {
            let children = &self.get(current)?.children;
            let next = *children
                .get(&names::fold(name))
                .ok_or(FsError::PathNotFound)?;
            if !self.get(next)?.node.is_dir {
                return Err(FsError::NotADirectory);
            }
            current = next;
        }
        Ok(current)
    }

    /// Лежит ли узел внутри каталога ancestor (или совпадает с ним).
    fn is_within(&self, mut id: u64, ancestor: u64) -> Result<bool> {
        while id != ROOT {
            if id == ancestor {
                return Ok(true);
            }
            id = self.get(id)?.parent;
        }
        Ok(ancestor == ROOT)
    }

    fn detach(&mut self, id: u64) -> Result<Entry> {
        let entry = self.entries.remove(&id).ok_or(FsError::NotFound)?;
        if let Some(parent) = self.entries.get_mut(&entry.parent) {
            parent.children.remove(&names::fold(&entry.name));
        }
        Ok(entry)
    }
}

/// Запись дерева для снимка. Родитель всегда идёт раньше потомков.
pub struct TreeEntry {
    /// Номер родителя в общем списке; у корня 0.
    pub parent: usize,
    pub name: Vec<u16>,
    pub node: Arc<Node>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub files: u64,
    pub directories: u64,
    /// Суммарный размер файлов.
    pub logical: u64,
    /// Память, выделенная под данные.
    pub resident: u64,
}

pub struct Volume {
    quota: Arc<Quota>,
    root: Arc<Node>,
    namespace: RwLock<Namespace>,
    next_id: AtomicU64,
    label: RwLock<Vec<u16>>,
}

impl Volume {
    pub fn new(limit: u64, label: &[u16], root: Meta) -> Result<Self> {
        let quota = Arc::new(Quota::new(limit));
        let root = Node::new(ROOT, true, root, &quota)?;
        let entry = Entry {
            parent: ROOT,
            name: Vec::new(),
            children: BTreeMap::new(),
            node: root.clone(),
        };
        let volume = Self {
            quota,
            root,
            namespace: RwLock::new(Namespace {
                entries: HashMap::from([(ROOT, entry)]),
            }),
            next_id: AtomicU64::new(ROOT + 1),
            label: RwLock::new(Vec::new()),
        };
        volume.set_label(label);
        Ok(volume)
    }

    pub fn limit(&self) -> u64 {
        self.quota.limit()
    }

    pub fn used(&self) -> u64 {
        self.quota.used()
    }

    pub fn root(&self) -> &Arc<Node> {
        &self.root
    }

    pub fn label(&self) -> Vec<u16> {
        self.label.read().clone()
    }

    pub fn set_label(&self, label: &[u16]) {
        *self.label.write() = label[..label.len().min(MAX_LABEL)].to_vec();
    }

    pub fn lookup(&self, path: &[u16]) -> Result<Arc<Node>> {
        let Some((dirs, name)) = names::split(path) else {
            return Ok(self.root.clone());
        };
        let namespace = self.namespace.read();
        let parent = namespace.get(namespace.walk(&dirs)?)?;
        let id = *parent
            .children
            .get(&names::fold(name))
            .ok_or(FsError::NotFound)?;
        Ok(namespace.get(id)?.node.clone())
    }

    pub fn create(
        &self,
        path: &[u16],
        is_dir: bool,
        meta: Meta,
        allocation: u64,
    ) -> Result<Arc<Node>> {
        let (dirs, name) = names::split(path).ok_or(FsError::AlreadyExists)?;
        let mut namespace = self.namespace.write();
        let parent = namespace.walk(&dirs)?;
        self.insert(&mut namespace, parent, name, is_dir, meta, allocation)
    }

    /// Создаёт узел в уже найденном каталоге.
    pub fn create_in(
        &self,
        parent: &Node,
        name: &[u16],
        is_dir: bool,
        meta: Meta,
    ) -> Result<Arc<Node>> {
        if !parent.is_dir {
            return Err(FsError::NotADirectory);
        }
        let mut namespace = self.namespace.write();
        self.insert(&mut namespace, parent.id, name, is_dir, meta, 0)
    }

    fn insert(
        &self,
        namespace: &mut Namespace,
        parent: u64,
        name: &[u16],
        is_dir: bool,
        meta: Meta,
        allocation: u64,
    ) -> Result<Arc<Node>> {
        names::validate(name)?;
        let key = names::fold(name);
        let directory = namespace.get_mut(parent)?;
        if directory.children.contains_key(&key) {
            return Err(FsError::AlreadyExists);
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let node = Node::new(id, is_dir, meta, &self.quota)?;
        if !is_dir && allocation > 0 {
            node.set_allocation(allocation)?;
        }
        directory.children.insert(key, id);
        directory.node.touch();
        namespace.entries.insert(
            id,
            Entry {
                parent,
                name: name.to_vec(),
                children: BTreeMap::new(),
                node: node.clone(),
            },
        );
        Ok(node)
    }

    /// Проверяет, можно ли удалить узел.
    pub fn can_remove(&self, node: &Node) -> Result<()> {
        if node.id == ROOT {
            return Err(FsError::AccessDenied);
        }
        if !self.namespace.read().get(node.id)?.children.is_empty() {
            return Err(FsError::NotEmpty);
        }
        Ok(())
    }

    /// Убирает узел из дерева. Данные освободятся вместе с последним
    /// открытым дескриптором.
    pub fn remove(&self, node: &Node) -> Result<()> {
        if node.id == ROOT {
            return Err(FsError::AccessDenied);
        }
        let mut namespace = self.namespace.write();
        if !namespace.get(node.id)?.children.is_empty() {
            return Err(FsError::NotEmpty);
        }
        let removed = namespace.detach(node.id)?;
        if let Ok(parent) = namespace.get(removed.parent) {
            parent.node.touch();
        }
        // Освобождение большого файла не должно держать блокировку дерева.
        drop(namespace);
        drop(removed);
        Ok(())
    }

    /// Переименовывает или перемещает узел. Вложенные файлы не обходятся.
    pub fn rename(&self, node: &Node, target: &[u16], replace: bool) -> Result<()> {
        if node.id == ROOT {
            return Err(FsError::AccessDenied);
        }
        let (dirs, name) = names::split(target).ok_or(FsError::AccessDenied)?;
        names::validate(name)?;
        let key = names::fold(name);

        let mut namespace = self.namespace.write();
        let target_parent = namespace.walk(&dirs)?;
        let source = namespace.get(node.id)?;
        let source_parent = source.parent;
        let source_key = names::fold(&source.name);

        if node.is_dir && namespace.is_within(target_parent, node.id)? {
            return Err(FsError::InvalidParameter);
        }
        let occupied = namespace
            .get(target_parent)?
            .children
            .get(&key)
            .copied()
            .filter(|&id| id != node.id);
        if let Some(id) = occupied {
            if !replace {
                return Err(FsError::AlreadyExists);
            }
            if namespace.get(id)?.node.is_dir {
                return Err(FsError::AccessDenied);
            }
        }

        let replaced = occupied.map(|id| namespace.detach(id)).transpose()?;
        namespace
            .get_mut(source_parent)?
            .children
            .remove(&source_key);
        namespace
            .get_mut(target_parent)?
            .children
            .insert(key, node.id);
        let entry = namespace.get_mut(node.id)?;
        entry.parent = target_parent;
        entry.name = name.to_vec();

        namespace.get(source_parent)?.node.touch();
        namespace.get(target_parent)?.node.touch();
        drop(namespace);
        drop(replaced);
        Ok(())
    }

    /// Перебирает содержимое каталога по алфавиту, начиная после имени after.
    /// Останавливается, когда visit вернёт false. Возвращает true, если
    /// каталог пройден до конца.
    pub fn list(
        &self,
        directory: &Node,
        after: Option<&[u16]>,
        mut visit: impl FnMut(&[u16], NodeInfo) -> bool,
    ) -> Result<bool> {
        if !directory.is_dir {
            return Err(FsError::NotADirectory);
        }
        let namespace = self.namespace.read();
        let start = match after {
            Some(name) => Bound::Excluded(names::fold(name)),
            None => Bound::Unbounded,
        };
        let children = &namespace.get(directory.id)?.children;
        for (_, &id) in children.range((start, Bound::Unbounded)) {
            let entry = namespace.get(id)?;
            if !visit(&entry.name, entry.node.info()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Находит в каталоге один файл, не перебирая остальные. Возвращает имя
    /// с исходным регистром букв.
    pub fn child(&self, directory: &Node, name: &[u16]) -> Result<(Vec<u16>, NodeInfo)> {
        if !directory.is_dir {
            return Err(FsError::NotADirectory);
        }
        let namespace = self.namespace.read();
        let children = &namespace.get(directory.id)?.children;
        let &id = children.get(&names::fold(name)).ok_or(FsError::NotFound)?;
        let entry = namespace.get(id)?;
        Ok((entry.name.clone(), entry.node.info()))
    }

    pub fn parent(&self, node: &Node) -> Result<Arc<Node>> {
        let namespace = self.namespace.read();
        let parent = namespace.get(node.id)?.parent;
        Ok(namespace.get(parent)?.node.clone())
    }

    /// Полный путь с тем регистром букв, с которым файлы были созданы.
    pub fn path_of(&self, node: &Node) -> Result<Vec<u16>> {
        let namespace = self.namespace.read();
        let mut parts = Vec::new();
        let mut id = node.id;
        while id != ROOT {
            let entry = namespace.get(id)?;
            parts.push(entry.name.as_slice());
            id = entry.parent;
        }
        Ok(names::join(parts.into_iter().rev()))
    }

    /// Мгновенный список всех узлов. Дерево блокируется только на время обхода.
    pub fn tree(&self) -> Vec<TreeEntry> {
        let namespace = self.namespace.read();
        let mut result = Vec::with_capacity(namespace.entries.len());
        let mut queue = vec![(ROOT, 0)];
        while let Some((id, parent)) = queue.pop() {
            let Ok(entry) = namespace.get(id) else {
                continue;
            };
            let index = result.len();
            result.push(TreeEntry {
                parent,
                name: entry.name.clone(),
                node: entry.node.clone(),
            });
            queue.extend(entry.children.values().map(|&child| (child, index)));
        }
        result
    }

    pub fn stats(&self) -> Stats {
        let mut stats = Stats::default();
        for entry in self.tree() {
            if entry.node.is_dir {
                stats.directories += 1;
            } else {
                stats.files += 1;
                entry.node.with_data(|data| {
                    stats.logical += data.size();
                    stats.resident += data.resident();
                });
            }
        }
        // Корень каталогом пользователя не считается.
        stats.directories -= 1;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::wide;

    const MIB: u64 = 1024 * 1024;

    fn volume(limit: u64) -> Volume {
        Volume::new(limit, &wide("TEST"), Meta::new(0, &[])).unwrap()
    }

    fn file(volume: &Volume, path: &str) -> Arc<Node> {
        volume
            .create(&wide(path), false, Meta::new(0, &[]), 0)
            .unwrap()
    }

    fn dir(volume: &Volume, path: &str) -> Arc<Node> {
        volume
            .create(&wide(path), true, Meta::new(0, &[]), 0)
            .unwrap()
    }

    fn names_in(volume: &Volume, directory: &Node, after: Option<&str>) -> Vec<String> {
        let after = after.map(wide);
        let mut names = Vec::new();
        volume
            .list(directory, after.as_deref(), |name, _| {
                names.push(String::from_utf16_lossy(name));
                true
            })
            .unwrap();
        names
    }

    #[test]
    fn lookup_ignores_case_and_keeps_original_name() {
        let volume = volume(MIB);
        dir(&volume, r"\Папка");
        let node = file(&volume, r"\папка\ReadMe.md");
        let found = volume.lookup(&wide(r"\ПАПКА\README.MD")).unwrap();
        assert!(Arc::ptr_eq(&node, &found));
        assert_eq!(volume.path_of(&found).unwrap(), wide(r"\Папка\ReadMe.md"));
    }

    #[test]
    fn distinguishes_missing_file_and_missing_path() {
        let volume = volume(MIB);
        file(&volume, r"\file");
        let error = |path: &str| volume.lookup(&wide(path)).err();
        assert_eq!(error(r"\none"), Some(FsError::NotFound));
        assert_eq!(error(r"\none\x"), Some(FsError::PathNotFound));
        assert_eq!(error(r"\file\x"), Some(FsError::NotADirectory));
    }

    #[test]
    fn renaming_directory_moves_subtree() {
        let volume = volume(MIB);
        let a = dir(&volume, r"\a");
        dir(&volume, r"\b");
        let inner = file(&volume, r"\a\file.txt");
        volume.rename(&a, &wide(r"\b\c"), false).unwrap();
        assert_eq!(volume.path_of(&inner).unwrap(), wide(r"\b\c\file.txt"));
        assert_eq!(volume.lookup(&wide(r"\a")).err(), Some(FsError::NotFound));
    }

    #[test]
    fn directory_cannot_move_into_itself() {
        let volume = volume(MIB);
        let a = dir(&volume, r"\a");
        dir(&volume, r"\a\b");
        for target in [r"\a\x", r"\a\b\x"] {
            let result = volume.rename(&a, &wide(target), false);
            assert_eq!(result, Err(FsError::InvalidParameter));
        }
        assert!(volume.lookup(&wide(r"\a\b")).is_ok());
    }

    #[test]
    fn rename_can_change_only_case() {
        let volume = volume(MIB);
        let node = file(&volume, r"\name");
        volume.rename(&node, &wide(r"\NAME"), false).unwrap();
        assert_eq!(names_in(&volume, volume.root(), None), ["NAME"]);
    }

    #[test]
    fn replacing_keeps_open_handle_alive() {
        let volume = volume(MIB);
        let old = file(&volume, r"\old");
        old.write(0, b"old data", WriteMode::At).unwrap();
        let new = file(&volume, r"\new");
        let result = volume.rename(&new, &wide(r"\old"), false);
        assert_eq!(result, Err(FsError::AlreadyExists));
        volume.rename(&new, &wide(r"\old"), true).unwrap();

        let mut buf = [0; 8];
        assert_eq!(old.read(0, &mut buf), Ok(8));
        assert_eq!(&buf, b"old data");
        assert!(Arc::ptr_eq(&volume.lookup(&wide(r"\old")).unwrap(), &new));
    }

    #[test]
    fn space_returns_after_last_handle_closes() {
        let volume = volume(MIB);
        let empty = volume.used();
        let node = file(&volume, r"\file");
        node.write(0, &[1; 50_000], WriteMode::At).unwrap();
        volume.remove(&node).unwrap();
        assert!(volume.used() > empty);
        drop(node);
        assert_eq!(volume.used(), empty);
    }

    #[test]
    fn non_empty_directory_is_protected() {
        let volume = volume(MIB);
        let directory = dir(&volume, r"\d");
        file(&volume, r"\d\f");
        assert_eq!(volume.can_remove(&directory), Err(FsError::NotEmpty));
        assert_eq!(volume.remove(&directory), Err(FsError::NotEmpty));
        assert_eq!(volume.remove(volume.root()), Err(FsError::AccessDenied));
    }

    #[test]
    fn listing_resumes_after_marker() {
        let volume = volume(MIB);
        for name in [r"\b", r"\A", r"\c", r"\D"] {
            file(&volume, name);
        }
        let root = volume.root();
        assert_eq!(names_in(&volume, root, None), ["A", "b", "c", "D"]);
        assert_eq!(names_in(&volume, root, Some("B")), ["c", "D"]);
        // Файл-маркер могли удалить между двумя запросами.
        assert_eq!(names_in(&volume, root, Some("bb")), ["c", "D"]);
    }

    #[test]
    fn child_is_found_by_name_in_any_case() {
        let volume = volume(MIB);
        let node = file(&volume, r"\Report.txt");
        let root = volume.root();
        let (name, info) = volume.child(root, &wide("REPORT.TXT")).unwrap();
        assert_eq!(name, wide("Report.txt"));
        assert_eq!(info.id, node.info().id);
        let missing = volume.child(root, &wide("Report"));
        assert_eq!(missing.err(), Some(FsError::NotFound));
        let not_directory = volume.child(&node, &wide("x"));
        assert_eq!(not_directory.err(), Some(FsError::NotADirectory));
    }

    #[test]
    fn empty_files_count_towards_limit() {
        let volume = volume(3 * NODE_COST);
        file(&volume, r"\1");
        file(&volume, r"\2");
        let result = volume.create(&wide(r"\3"), false, Meta::new(0, &[]), 0);
        assert_eq!(result.err(), Some(FsError::DiskFull));
        assert_eq!(names_in(&volume, volume.root(), None), ["1", "2"]);
    }

    #[test]
    fn write_modes() {
        let volume = volume(MIB);
        let node = file(&volume, r"\f");
        assert_eq!(node.write(0, b"12345", WriteMode::At), Ok(5));
        assert_eq!(node.write(0, b"67", WriteMode::Append), Ok(2));
        assert_eq!(node.write(5, b"abcdef", WriteMode::Constrained), Ok(2));
        assert_eq!(node.write(99, b"z", WriteMode::Constrained), Ok(0));
        let mut buf = [0; 16];
        assert_eq!(node.read(0, &mut buf), Ok(7));
        assert_eq!(&buf[..7], b"12345ab");
        assert_eq!(node.read(7, &mut buf), Err(FsError::EndOfFile));
    }

    #[test]
    fn parallel_work_keeps_accounting_exact() {
        let volume = volume(64 * MIB);
        let empty = volume.used();
        std::thread::scope(|scope| {
            for thread in 0..8_u8 {
                let volume = &volume;
                scope.spawn(move || {
                    for round in 0..50 {
                        let path = format!(r"\{thread}-{round}");
                        let node = file(volume, &path);
                        node.write(0, &[thread + 1; 70_000], WriteMode::At).unwrap();
                        let mut buf = vec![0; 70_000];
                        assert_eq!(node.read(0, &mut buf), Ok(70_000));
                        assert!(buf.iter().all(|&byte| byte == thread + 1));
                        volume.remove(&node).unwrap();
                    }
                });
            }
        });
        assert_eq!(volume.used(), empty);
    }
}
