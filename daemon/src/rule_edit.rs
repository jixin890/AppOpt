use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::sync::Mutex;

use crate::config::{close_like, comment_at, parse_outer, spec_eq, split_rule_line, split_single_line, strip_comment, OuterLine};

pub enum RuleEdit {
    Ok,
    NotFound,
    Conflict,
    Malformed,
    IoErr,
}

static WRITE_LOCK: Mutex<()> = Mutex::new(());

enum PkgLine {
    Standalone(usize),
    OpenInline(usize),
    BareOpen(usize),
    BarePending(usize),
}

#[derive(Clone, Copy)]
struct ThreadLoc {
    idx: usize,
    single: bool,
    closed: bool,
    open: bool,
}

struct Target {
    pkg_line: Option<PkgLine>,
    standalone_lines: Vec<usize>,
    block_open: Option<usize>,
    block_close: Option<usize>,
    threads: HashMap<String, Vec<ThreadLoc>>,
    unterminated: bool,
}

fn target_scan(lines: &[String], pkg: &str) -> Target {
    let mut t = Target {
        pkg_line: None,
        standalone_lines: Vec::new(),
        block_open: None,
        block_close: None,
        threads: HashMap::new(),
        unterminated: false,
    };
    let mut pending: Option<usize> = None;
    let mut in_block = false;
    let mut target_block = false;

    let block_close = |t: &mut Target, target_block: &mut bool, i: usize| {
        if *target_block && t.block_close.is_none() {
            t.block_close = Some(i);
        }
        *target_block = false;
    };
    let block_open = |t: &mut Target, i: usize| {
        if t.block_close.is_none() {
            t.block_open = Some(i);
        }
    };

    for (i, raw) in lines.iter().enumerate() {
        let p = raw.trim();
        if p.is_empty() || p.starts_with('#') || p.starts_with("//") {
            continue;
        }

        if in_block {
            if close_like(p) {
                in_block = false;
                block_close(&mut t, &mut target_block, i);
                continue;
            }
            match split_rule_line(p) {
                Some((name, _, closed)) => {
                    if target_block && !name.is_empty() {
                        t.threads.entry(name.to_string()).or_default().push(ThreadLoc {
                            idx: i,
                            single: false,
                            closed,
                            open: false,
                        });
                    }
                    if closed {
                        in_block = false;
                        block_close(&mut t, &mut target_block, i);
                    }
                }
                None => {
                    if p.contains('}') {
                        in_block = false;
                        block_close(&mut t, &mut target_block, i);
                    }
                }
            }
            continue;
        }

        match parse_outer(p) {
            OuterLine::Single { pkg: pg, thread: th, open, .. } => {
                pending = None;
                if pg == pkg && !th.is_empty() {
                    t.threads.entry(th.to_string()).or_default().push(ThreadLoc {
                        idx: i,
                        single: true,
                        closed: false,
                        open,
                    });
                }
                if open {
                    in_block = true;
                    if pg == pkg {
                        target_block = true;
                        block_open(&mut t, i);
                    }
                }
            }
            OuterLine::Rule { pkg: pg, open, .. } => {
                if open {
                    in_block = true;
                    pending = None;
                    if pg == pkg {
                        target_block = true;
                        block_open(&mut t, i);
                        if t.pkg_line.is_none() {
                            t.pkg_line = Some(PkgLine::OpenInline(i));
                        }
                    }
                } else {
                    pending = None;
                    if pg == pkg {
                        t.standalone_lines.push(i);
                        if t.pkg_line.is_none() {
                            t.pkg_line = Some(PkgLine::Standalone(i));
                        }
                    }
                }
            }
            OuterLine::BareOpen { pkg: owner } => {
                if !owner.is_empty() {
                    pending = None;
                    in_block = true;
                    if owner == pkg {
                        target_block = true;
                        block_open(&mut t, i);
                        if t.pkg_line.is_none() {
                            t.pkg_line = Some(PkgLine::BareOpen(i));
                        }
                    }
                } else if let Some(pi) = pending.take() {
                    in_block = true;
                    if let OuterLine::Pending { pkg: pp } = parse_outer(lines[pi].trim())
                        && pp == pkg
                    {
                        target_block = true;
                        block_open(&mut t, i);
                        if t.pkg_line.is_none() {
                            t.pkg_line = Some(PkgLine::BarePending(pi));
                        }
                    }
                }
            }
            OuterLine::Pending { .. } => {
                pending = Some(i);
            }
            OuterLine::Junk => {
                pending = None;
            }
        }
    }

    t.unterminated = in_block;
    t
}

impl Target {
    fn singles(&self) -> impl Iterator<Item = &ThreadLoc> {
        self.threads.values().flatten().filter(|l| l.single)
    }
    fn any_line(&self) -> bool {
        self.pkg_line.is_some() || self.singles().next().is_some()
    }
}

fn normalize_singles(lines: &mut Vec<String>, pkg: &str) {
    let t = target_scan(lines, pkg);
    let mut items: Vec<(ThreadLoc, String)> = Vec::new();
    for loc in t.singles() {
        let raw_line = lines[loc.idx].trim();
        let raw = strip_comment(raw_line);
        let body = raw.strip_suffix('{').map(str::trim_end).unwrap_or(raw);
        if let Some((_, th, cp)) = split_single_line(body) {
            let line = with_comment(&format!("\t{}={}", th, cp), raw_line);
            items.push((*loc, line));
        }
    }
    if items.is_empty() {
        return;
    }
    items.sort_unstable_by_key(|(l, _)| l.idx);
    if t.block_close.is_none()
        && (items.iter().any(|(l, _)| l.open) || !matches!(t.pkg_line, None | Some(PkgLine::Standalone(_))))
    {
        return;
    }

    let at = items[0].0.idx;
    for (loc, _) in items.iter().rev() {
        line_remove(lines, pkg, loc);
    }
    let items: Vec<String> = items.into_iter().map(|(_, line)| line).collect();

    let t2 = target_scan(lines, pkg);
    if let Some(close) = t2.block_close {
        for (off, line) in items.into_iter().enumerate() {
            lines.insert(close + off, line);
        }
    } else if let Some(PkgLine::Standalone(i)) = t2.pkg_line {
        lines[i] = with_comment(
            &format!("{} {{", strip_comment(lines[i].trim()).trim_end()),
            &lines[i].clone(),
        );
        let chunk: Vec<String> = items
            .into_iter()
            .chain(std::iter::once("}".to_string()))
            .collect();
        lines.splice(i + 1..i + 1, chunk);
    } else {
        let chunk: Vec<String> = std::iter::once(bare_open_line(pkg))
            .chain(items)
            .chain(std::iter::once("}".to_string()))
            .collect();
        let at = at.min(lines.len());
        lines.splice(at..at, chunk);
    }
}

/// 给行设置/清除应用名注释：Some(名) 写 ` # 名`（替换旧注释），Some("") 清除，None 不动
fn with_app_name(line: &str, name: Option<&str>) -> String {
    match name {
        None => line.to_string(),
        Some("") => strip_comment(line.trim_end()).trim_end().to_string(),
        Some(n) => format!("{} # {}", strip_comment(line.trim_end()).trim_end(), n),
    }
}

fn bare_open_line(pkg: &str) -> String {
    if pkg.contains('=') { format!("{pkg}= {{") } else { format!("{pkg} {{") }
}

fn with_comment(new_line: &str, old: &str) -> String {
    match comment_at(old) {
        Some(at) => format!("{}{}", new_line, &old[at..]),
        None => new_line.to_string(),
    }
}

fn spec_swap(raw: &str, cpus: &str) -> String {
    let cut = comment_at(raw).unwrap_or(raw.len());
    let Some(eq) = spec_eq(&raw[..cut]).or_else(|| raw[..cut].rfind('=')) else {
        return raw.into();
    };
    let rhs = &raw[eq + 1..cut];
    let val = rhs.trim_start();
    let lead = rhs.len() - val.len();
    let v_end = val
        .find(|c: char| c.is_whitespace() || c == '{' || c == '}')
        .unwrap_or(val.len());
    let tail: String = val[v_end..]
        .chars()
        .filter(|c| c.is_whitespace() || *c == '{' || *c == '}')
        .collect();
    format!("{}{}{}{}", &raw[..eq + 1 + lead], cpus, tail, &raw[cut..])
}

fn line_remove(lines: &mut Vec<String>, pkg: &str, loc: &ThreadLoc) {
    if loc.open {
        lines[loc.idx] = with_comment(&bare_open_line(pkg), &lines[loc.idx]);
    } else if loc.closed {
        lines[loc.idx] = with_comment("}", &lines[loc.idx]);
    } else {
        lines.remove(loc.idx);
    }
}

fn file_write(path: &str, lines: &[String]) -> RuleEdit {
    let mut out = lines.join("\n");
    out.push('\n');
    let tmp = format!("{}.tmp", path);
    // 保留原文件权限，rename 后 fsync 父目录防断电丢更新
    let orig_mode = {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).map(|m| m.permissions().mode()).unwrap_or(0o644)
    };
    let res = (|| -> std::io::Result<()> {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = fs::OpenOptions::new()
            .write(true).create(true).truncate(true).mode(orig_mode).open(&tmp)?;
        f.write_all(out.as_bytes())?;
        f.sync_all()?;
        drop(f);
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(orig_mode));
        fs::rename(&tmp, path)?;
        if let Some(parent) = std::path::Path::new(path).parent() {
            if let Ok(d) = fs::File::open(parent) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    })();
    if res.is_ok() {
        RuleEdit::Ok
    } else {
        RuleEdit::IoErr
    }
}

/// 读规则文件：不存在按空文件，其余读取失败（非 UTF-8/IO）禁止写回覆盖
fn read_lines(path: &str) -> Result<Vec<String>, RuleEdit> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.strip_prefix('\u{feff}').unwrap_or(&text)
            .lines().map(String::from).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(RuleEdit::IoErr),
    }
}

pub fn rule_upsert(path: &str, pkg: &str, thread: &str, cpus: &str, name: Option<&str>) -> RuleEdit {
    let _guard = crate::lock_ignore_poison(&WRITE_LOCK);
    let mut lines: Vec<String> = match read_lines(path) {
        Ok(l) => l,
        Err(e) => return e,
    };
    // 253 对齐: 无块语法的包保持单行 pkg{thread}= 格式, 不整包改写成块
    let pre = target_scan(&lines, pkg);
    if pre.block_open.is_some() {
        normalize_singles(&mut lines, pkg);
    }
    let t = target_scan(&lines, pkg);

    if thread.is_empty() {
        match t.pkg_line {
            Some(PkgLine::Standalone(_)) => {
                // 重复包级行：改最后一条（解析器后写覆盖口径），删其余重复
                let last = *t.standalone_lines.last().unwrap();
                lines[last] = with_app_name(&spec_swap(&lines[last], cpus), name);
                for i in t.standalone_lines[..t.standalone_lines.len() - 1].iter().rev() {
                    lines.remove(*i);
                }
            }
            Some(PkgLine::BarePending(i)) => {
                lines[i] = with_app_name(&with_comment(&format!("{}={} {{", pkg, cpus), &lines[i]), name);
                if let Some(open) = t.block_open
                    && matches!(parse_outer(lines[open].trim()), OuterLine::BareOpen { pkg: "" })
                {
                    lines.remove(open);
                }
            }
            Some(PkgLine::OpenInline(i)) => {
                lines[i] = with_app_name(&spec_swap(&lines[i], cpus), name);
            }
            Some(PkgLine::BareOpen(i)) => {
                lines[i] = with_app_name(&with_comment(&format!("{}={} {{", pkg, cpus), &lines[i]), name);
            }
            None if t.unterminated => return RuleEdit::Malformed,
            None => lines.push(with_app_name(&format!("{}={}", pkg, cpus), name)),
        }
    } else if let Some(locs) = t.threads.get(thread) {
        let last = locs.last().copied().unwrap();
        // 线程行已有注释保留；显式传 name 时写到该行（解析时归属本包）
        lines[last.idx] = with_app_name(&spec_swap(&lines[last.idx], cpus), name);
        for loc in locs[..locs.len() - 1].iter().rev() {
            line_remove(&mut lines, pkg, loc);
        }
    } else if let Some(close) = t.block_close {
        lines.insert(close, with_app_name(&format!("\t{}={}", thread, cpus), name));
    } else if let Some(PkgLine::Standalone(i)) = t.pkg_line {
        // 转块语法时应用名注释移到 { 之后保留，不被注释吞掉 {
        lines[i] = with_app_name(
            &with_comment(
                &format!("{} {{", strip_comment(lines[i].trim()).trim_end()),
                &lines[i].clone(),
            ),
            name,
        );
        lines.splice(i + 1..i + 1, [format!("\t{}={}", thread, cpus), "}".to_string()]);
    } else if t.unterminated {
        return RuleEdit::Malformed;
    } else {
        lines.push(with_app_name(&format!("{}{{{}}}={}", pkg, thread, cpus), name));
    }

    file_write(path, &lines)
}

pub fn rule_delete(path: &str, pkg: &str, thread: &str) -> RuleEdit {
    let _guard = crate::lock_ignore_poison(&WRITE_LOCK);
    let mut lines: Vec<String> = match read_lines(path) {
        Ok(l) => l,
        Err(e) => return e,
    };
    // 253 对齐: 无块语法的包保持单行 pkg{thread}= 格式, 不整包改写成块
    let pre = target_scan(&lines, pkg);
    if pre.block_open.is_some() {
        normalize_singles(&mut lines, pkg);
    }
    let t = target_scan(&lines, pkg);

    if thread.is_empty() {
        match t.pkg_line {
            Some(PkgLine::Standalone(_)) => {
                for i in t.standalone_lines.iter().rev() {
                    lines.remove(*i);
                }
            }
            Some(PkgLine::OpenInline(i)) => {
                lines[i] = with_comment(&bare_open_line(pkg), &lines[i].clone());
            }
            _ => return RuleEdit::NotFound,
        }
    } else if let Some(locs) = t.threads.get(thread) {
        for loc in locs.iter().rev() {
            line_remove(&mut lines, pkg, loc);
        }
        // 删空块不留 `pkg { }` 残留(会被计为无效规则)
        let t2 = target_scan(&lines, pkg);
        if t2.threads.is_empty()
            && matches!(t2.pkg_line, Some(PkgLine::BareOpen(_)) | Some(PkgLine::BarePending(_)))
        {
            let mut del: Vec<usize> = Vec::new();
            if let Some(o) = t2.block_open { del.push(o); }
            if let Some(c) = t2.block_close { del.push(c); }
            if let Some(PkgLine::BarePending(i)) = t2.pkg_line { del.push(i); }
            del.sort_unstable();
            del.dedup();
            for i in del.into_iter().rev() {
                if i < lines.len() { lines.remove(i); }
            }
        }
    } else {
        return RuleEdit::NotFound;
    }

    file_write(path, &lines)
}

pub fn rule_delete_pkg(path: &str, pkg: &str) -> RuleEdit {
    let _guard = crate::lock_ignore_poison(&WRITE_LOCK);
    let mut lines: Vec<String> = match read_lines(path) {
        Ok(l) => l,
        Err(e) => return e,
    };
    normalize_singles(&mut lines, pkg);

    let mut removed = false;
    loop {
        let t = target_scan(&lines, pkg);
        let mut del: Vec<usize> = Vec::new();
        match t.pkg_line {
            Some(PkgLine::Standalone(i))
            | Some(PkgLine::OpenInline(i))
            | Some(PkgLine::BareOpen(i))
            | Some(PkgLine::BarePending(i)) => del.push(i),
            None => {
                if !t.any_line() {
                    break;
                }
            }
        }
        if let Some(open) = t.block_open {
            let end = t
                .block_close
                .or_else(|| t.threads.values().flatten().filter(|l| !l.single).map(|l| l.idx).max())
                .unwrap_or(open);
            del.extend(open..=end);
        }
        del.extend(t.singles().map(|l| l.idx));

        del.sort_unstable();
        del.dedup();
        for i in del.into_iter().rev() {
            lines.remove(i);
        }
        removed = true;
    }

    if !removed {
        return RuleEdit::NotFound;
    }
    file_write(path, &lines)
}

pub fn rule_rename(path: &str, old: &str, new: &str) -> RuleEdit {
    let _guard = crate::lock_ignore_poison(&WRITE_LOCK);
    let mut lines: Vec<String> = match read_lines(path) {
        Ok(l) => l,
        Err(e) => return e,
    };
    normalize_singles(&mut lines, old);
    if !target_scan(&lines, old).any_line() {
        return RuleEdit::NotFound;
    }
    if target_scan(&lines, new).any_line() {
        return RuleEdit::Conflict;
    }

    loop {
        let t = target_scan(&lines, old);
        let mut idxs: Vec<usize> = t.singles().map(|l| l.idx).collect();
        if let Some(
            PkgLine::Standalone(i)
            | PkgLine::OpenInline(i)
            | PkgLine::BareOpen(i)
            | PkgLine::BarePending(i),
        ) = t.pkg_line
        {
            idxs.push(i);
        }
        if idxs.is_empty() {
            break;
        }
        for i in idxs {
            if let Some(rest) = lines[i].trim().strip_prefix(old) {
                let tail = match (new.contains('='), rest.trim()) {
                    (true, "" | "=") => "=",
                    (true, "{") => "= {",
                    _ => rest,
                };
                lines[i] = format!("{}{}", new, tail);
            }
        }
    }
    file_write(path, &lines)
}
