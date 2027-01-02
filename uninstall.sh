#!/system/bin/sh
# uninstall.sh - 卸载清理（v254：先停看护再停守护）
# 1. 停守护（pid 文件 + /proc 身份校验，防误杀同名进程），含 eBPF 辅助进程
# 2. 把自建 cpuset 组内任务移回根组并删组（默认组名 AppOpt，
#    若 AppOpt.json 里配置了 cpuset_name 则以配置名为准，默认组一并清）
# 3. 清运行时残留（pid/锁/token/日志/.bak 等）
# applist.conf 与 AppOpt.json 不在此删除，模块目录由管理器整体移除。
export PATH="${PATH}:/data/adb/magisk:/data/adb/ksu/bin:/data/adb/ap/bin"
case "$0" in
	*/*) MODDIR="${0%/*}" ;;
	*) MODDIR="$(pwd 2>/dev/null)" ;;
esac
case "$MODDIR" in
	/*) ;;
	*) MODDIR="$(cd "$MODDIR" 2>/dev/null && pwd)" ;;
esac
if [ -z "$MODDIR" ] || [ ! -f "${MODDIR}/module.prop" ]; then
	[ -d "/data/adb/modules/AppOpt_Jixin" ] && MODDIR="/data/adb/modules/AppOpt_Jixin"
fi
[ -n "$MODDIR" ] || exit 0

PID_FILE="${MODDIR}/runtime/AppOpt.pid"
LOCK_DIR="${MODDIR}/runtime/.service.lock"
TRIM_PID_FILE="${MODDIR}/runtime/.logtrim.pid"
DAEMON_BIN="${MODDIR}/AppOpt"
EBPF_BIN="${MODDIR}/AppOpt-ebpf"
# cpuset 挂载根（守护固定使用 /dev/cpuset），可用环境变量覆盖便于测试
CPUSET_ROOT="${APPOPT_CPUSET_ROOT:-/dev/cpuset}"


proc_starttime_of() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || { echo ""; return; }
	_rest="${_st##*) }"; _n=0
	for _f in $_rest; do _n=$((_n+1)); [ "$_n" = "20" ] && { echo "$_f"; return; }; done
	echo ""
}
proc_is_zombie() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || return 1
	_rest="${_st##*) }"
	[ "${_rest%% *}" = "Z" ]
}
pid_gone() { [ ! -d "/proc/$1" ] || proc_is_zombie "$1"; }
lock_owner_alive() {
	# $1=owner串 pid 或 pid-starttime；pid 复用（starttime 不符）视为已死
	_lpid="${1%%-*}"; _lstart=""
	case "$1" in *-*) _lstart="${1#*-}" ;; esac
	case "$_lpid" in ''|*[!0-9]*) return 1 ;; esac
	pid_gone "$_lpid" && return 1
	[ -z "$_lstart" ] && return 0
	[ "$(proc_starttime_of "$_lpid")" = "$_lstart" ]
}

# 有界读取 cmdline，结果入 CMD_LINE（理由同 service.sh）
CMD_LINE=""
_CMDLINE_TIMEOUT=""
cmdline_of() {
	CMD_LINE=""
	[ -n "$1" ] && [ -r "$1" ] || return 1
	if [ -z "$_CMDLINE_TIMEOUT" ]; then
		if command -v timeout >/dev/null 2>&1; then _CMDLINE_TIMEOUT=1; else _CMDLINE_TIMEOUT=0; fi
	fi
	if [ "$_CMDLINE_TIMEOUT" = "1" ]; then
		CMD_LINE="$(timeout -k 1 1 sh -c 'tr "\0" " " < "$1"' _ "$1" 2>/dev/null)"
	else
		CMD_LINE="$(tr '\0' ' ' < "$1" 2>/dev/null)"
	fi
}

# 身份校验：pid 必须是本模块目录下指定二进制的进程才算自家进程
is_our_pid() {
	_pid="$1"
	_bin="$2"
	case "$_pid" in ''|*[!0-9]*) return 1 ;; esac
	[ -d "/proc/${_pid}" ] || return 1
	proc_is_zombie "$_pid" && return 1
	_exe="$(readlink "/proc/${_pid}/exe" 2>/dev/null)"
	_exe="${_exe% (deleted)}"
	[ "$_exe" = "$_bin" ] && return 0
	cmdline_of "/proc/${_pid}/cmdline" || return 1
	# shellcheck disable=SC2086
	set -- $CMD_LINE
	[ "${1:-}" = "$_bin" ] || [ "${2:-}" = "$_bin" ]
}

# 收集全部自家进程 pid（主守护 + eBPF 辅助）：pid 文件与全表扫描取并集，
# 每一路都经身份校验，同名他人进程不会被列入。
collect_our_pids() {
	_found=""
	if [ -f "$PID_FILE" ]; then
		_pid="$(cat "$PID_FILE" 2>/dev/null)"
		if is_our_pid "$_pid" "$DAEMON_BIN"; then
			_found="$_pid"
		fi
	fi
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		case "$_comm" in
			AppOpt) _bin="$DAEMON_BIN" ;;
			AppOpt-ebpf) _bin="$EBPF_BIN" ;;
			*) continue ;;
		esac
		_pid="${_d#/proc/}"
		case " ${_found} " in
			*" ${_pid} "*) continue ;;
		esac
		if is_our_pid "$_pid" "$_bin"; then
			_found="${_found} ${_pid}"
		fi
	done
	echo "$_found"
}

# 先停看护再停守护（v254）：看护会把死了的守护自动拉起，
# 顺序反了卸载中途守护会被拉回来。pid 文件为 pid 或
# pid-starttime，身份对上才杀，pid 复用不误杀。
stop_keeper() {
	[ -f "$TRIM_PID_FILE" ] || return 0
	_owner="$(cat "$TRIM_PID_FILE" 2>/dev/null)"
	_pid="${_owner%%-*}"
	case "$_pid" in ''|*[!0-9]*) return 0 ;; esac
	pid_gone "$_pid" && return 0
	case "$_owner" in
		*-*)
			lock_owner_alive "$_owner" || return 0
			;;
		*)
			cmdline_of "/proc/${_pid}/cmdline"
			case "$CMD_LINE" in
				*"${MODDIR}/service.sh"*) ;;
				*) return 0 ;;
			esac
			_owner="${_pid}-$(proc_starttime_of "$_pid")"
			;;
	esac
	kill "$_pid" 2>/dev/null
	# 必须等看护真退出：只发 TERM 就停守护，看护拉起中的 service
	# 子进程（旧版无 trap 连带杀）会在卸载后把守护拉回来
	_i=0
	while [ "$_i" -lt 15 ] && ! pid_gone "$_pid"; do sleep 0.2; _i=$((_i + 1)); done
	if ! pid_gone "$_pid" && lock_owner_alive "$_owner"; then
		kill -9 "$_pid" 2>/dev/null
		_i=0
		while [ "$_i" -lt 10 ] && ! pid_gone "$_pid"; do sleep 0.2; _i=$((_i + 1)); done
	fi
	pid_gone "$_pid"
}

stop_daemon() {
	stop_keeper
	_targets="$(collect_our_pids)"
	for _pid in $_targets; do
		kill "$_pid" 2>/dev/null
	done
	_i=0
	while [ "$_i" -lt 5 ]; do
		_alive=""
		for _pid in $_targets; do
			pid_gone "$_pid" || _alive="${_alive} ${_pid}"
		done
		[ -z "$_alive" ] && break
		sleep 1
		_i=$((_i + 1))
	done
	for _pid in $_targets; do
		if ! pid_gone "$_pid" && { is_our_pid "$_pid" "$DAEMON_BIN" || is_our_pid "$_pid" "$EBPF_BIN"; }; then
			kill -9 "$_pid" 2>/dev/null
		fi
	done
	# KILL 后等待确认退出，垂死守护不再重写残留
	_i=0
	while [ "$_i" -lt 5 ]; do
		_alive=""
		for _pid in $_targets; do
			{ is_our_pid "$_pid" "$DAEMON_BIN" || is_our_pid "$_pid" "$EBPF_BIN"; } && _alive="${_alive} ${_pid}"
		done
		[ -z "$_alive" ] && break
		sleep 1; _i=$((_i + 1))
	done
	# 看护已在停守护前先停，这里再兜底一次防拉起竞态
	stop_keeper
	_keeper_rc=$?
	[ -z "$_alive" ] && [ "$_keeper_rc" = "0" ]
}

# 把一个 cpuset 组的 tasks 全部移回根组（先快照再逐个写，写失败忽略：
# 任务可能已退出）。根组 tasks 不存在时无处可移，直接返回失败。
move_tasks_to_root() {
	_tasks_file="$1"
	[ -f "$_tasks_file" ] || return 0
	[ -f "${CPUSET_ROOT}/tasks" ] || return 1
	_tids="$(cat "$_tasks_file" 2>/dev/null)"
	for _tid in $_tids; do
		case "$_tid" in ''|*[!0-9]*) continue ;; esac
		echo "$_tid" >> "${CPUSET_ROOT}/tasks" 2>/dev/null
	done
	return 0
}

# 删一个 cpuset 组：子组（CPU 范围名）先移任务再删，最后处理基组本身。
# 多轮重试，应对任务退出/迁移的竞态。普通目录形态（测试）下 rmdir 会被
# 控制文件挡住，此时删掉组内控制文件再 rmdir；真实 cgroupfs 上 rm 必然
# 失败且被忽略，不影响正常删组。
remove_cpuset_group() {
	# 系统保留组永不删（配置误写 top-app 等时保护系统组）
	# 白名单：只删合法单段组名（与守护 valid_cpuset_name 同口径），
	# 系统保留组/路径穿越/通配符一律不删
	case "$1" in
		''|.*|*/*|*\\*|*..*|*[!A-Za-z0-9_.-]*|foreground|background|top-app|system|system-background|restricted|system-control-apps|tasks|cpus|mems|cgroup.procs|cpu_exclusive|mem_exclusive|sched_load_balance|notify_on_release)
			return 0 ;;
	esac
	[ "${#1}" -ge 64 ] && return 0
	_base="${CPUSET_ROOT}/$1"
	[ -d "$_base" ] || return 0
	_round=0
	while [ "$_round" -lt 3 ] && [ -d "$_base" ]; do
		for _sub in "${_base}"/*/; do
			[ -d "$_sub" ] || continue
			move_tasks_to_root "${_sub}tasks"
			rmdir "$_sub" 2>/dev/null || {
				rm -f "${_sub}tasks" "${_sub}cpus" "${_sub}mems" \
					"${_sub}cpu_exclusive" "${_sub}mem_exclusive" \
					"${_sub}sched_load_balance" "${_sub}sched_relax_domain_level" \
					"${_sub}memory_pressure_enabled" "${_sub}memory_spread_page" \
					"${_sub}memory_spread_slab" 2>/dev/null
				rmdir "$_sub" 2>/dev/null
			}
		done
		move_tasks_to_root "${_base}/tasks"
		rmdir "$_base" 2>/dev/null || {
			rm -f "${_base}/tasks" "${_base}/cpus" "${_base}/mems" \
				"${_base}/cpu_exclusive" "${_base}/mem_exclusive" \
				"${_base}/sched_load_balance" "${_base}/sched_relax_domain_level" \
				"${_base}/memory_pressure_enabled" "${_base}/memory_spread_page" \
				"${_base}/memory_spread_slab" 2>/dev/null
			rmdir "$_base" 2>/dev/null
		}
		_round=$((_round + 1))
		[ -d "$_base" ] && sleep 1
	done
}

# 默认基组实际落点为系统组 system-control-apps 时，只清其下本模块
# 建的掩码子组（纯数字/逗号/连字符名），系统组本身永不删、任务移回根组
remove_system_base_subgroups() {
	_base="${CPUSET_ROOT}/system-control-apps"
	[ -d "$_base" ] || return 0
	for _sub in "${_base}"/*/; do
		[ -d "$_sub" ] || continue
		_sname="${_sub%/}"; _sname="${_sname##*/}"
		case "$_sname" in
			''|*[!0-9,-]*) continue ;;
		esac
		move_tasks_to_root "${_sub}tasks"
		rmdir "$_sub" 2>/dev/null || {
			rm -f "${_sub}tasks" "${_sub}cpus" "${_sub}mems" 2>/dev/null
			rmdir "$_sub" 2>/dev/null
		}
	done
}

# 从 AppOpt.json 读 cpuset_name（简单提取 + 合法性校验，非法则回退默认 AppOpt）
configured_cpuset_name() {
	_name=""
	if [ -f "${MODDIR}/AppOpt.json" ]; then
		_name="$(sed -n 's/.*"cpuset_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "${MODDIR}/AppOpt.json" 2>/dev/null | head -n 1)"
	fi
	case "$_name" in
		''|.*|*/*|*\\*|*..*|*[!A-Za-z0-9_.-]*|foreground|background|top-app|system|system-background|restricted|system-control-apps|tasks|cpus|mems|cgroup.procs|cpu_exclusive|mem_exclusive|sched_load_balance|notify_on_release)
			_name="AppOpt" ;;
	esac
	[ "${#_name}" -ge 64 ] && _name="AppOpt"
	echo "$_name"
}

# 与 service.sh 共用单实例锁，避免卸载途中守护被重新拉起；
# 等待超时也继续清理（卸载不能因锁失败而放弃）。
# 夺残留锁：mv 原子搬走（多等待者只有一个成功），旧版 rm -rf
# 竞态下会删掉别人刚建的新锁致双持锁。搬走后复查 owner，
# 若此刻活着（夺到了新锁）尽量放回并放弃夺锁。
steal_lock() {
	_trash="${LOCK_DIR}.steal.$$"
	rm -rf "$_trash" 2>/dev/null
	mv "$LOCK_DIR" "$_trash" 2>/dev/null || return 1
	_towner="$(cat "${_trash}/pid" 2>/dev/null)"
	case "$_towner" in
		''|*[!0-9-]*) ;;
		*)
			if lock_owner_alive "$_towner"; then
				[ -d "$LOCK_DIR" ] || mv "$_trash" "$LOCK_DIR" 2>/dev/null
				rm -rf "$_trash" 2>/dev/null
				return 1
			fi
			;;
	esac
	rm -rf "$_trash" 2>/dev/null
	return 0
}
# 建锁后写 owner 并回读校验：夺锁竞态下 owner 文件可能被
# 另一方改写，回读不符说明没真正持锁，必须重试不能进临界区
MY_LOCK_OWNER=""
lock_try_create() {
	mkdir "$LOCK_DIR" 2>/dev/null || return 1
	MY_LOCK_OWNER="$$-$(proc_starttime_of $$)"
	if ! echo "$MY_LOCK_OWNER" > "${LOCK_DIR}/pid" 2>/dev/null; then
		rmdir "$LOCK_DIR" 2>/dev/null
		return 1
	fi
	[ "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" = "$MY_LOCK_OWNER" ]
}
release_lock() {
	[ "${LOCK_HELD:-0}" = "1" ] || return 0
	LOCK_HELD=0
	[ "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" = "$MY_LOCK_OWNER" ] || return 0
	rm -f "${LOCK_DIR}/pid" 2>/dev/null
	rmdir "$LOCK_DIR" 2>/dev/null
}
acquire_lock() {
	_tries=0
	while :; do
		lock_try_create && return 0
		_owner="$(cat "${LOCK_DIR}/pid" 2>/dev/null)"
		case "$_owner" in
			''|*[!0-9-]*)
				[ "$_tries" -ge 5 ] && steal_lock
				;;
			*)
				lock_owner_alive "$_owner" || steal_lock
				;;
		esac
		_tries=$((_tries + 1))
		[ "$_tries" -ge 10 ] && return 1
		sleep 1
	done
}

LOCK_HELD=0
acquire_lock && LOCK_HELD=1

_stop_ok=1
stop_daemon || _stop_ok=0

# 进程开关恢复：Joyose 组件 / irqbalance 服务 / oiface 交还系统
# （control.sh restore 不受 disable/remove 拦截；脚本不存在则跳过）
# 限时 45 秒：pm/dumpsys 卡住不能让卸载无限等（control 内部
# 外部命令另有限时，超时杀 shell 后其子进程至多再跑数秒）
if [ -f "${MODDIR}/Scripts/control.sh" ]; then
	if command -v timeout >/dev/null 2>&1; then
		timeout -k 2 45 sh "${MODDIR}/Scripts/control.sh" restore
	else
		sh "${MODDIR}/Scripts/control.sh" restore
	fi
fi
# 二次清扫：锁没拿到/看护子进程竞态下，restore 期间可能有守护
# 被拉回来；清理残留前再停一遍，否则模块删了守护还活着绑核
stop_daemon || _stop_ok=0

# 配置组与默认组都清（改过名时旧组可能仍有任务残留），同名只清一次
_cfg_name="$(configured_cpuset_name)"
remove_cpuset_group "$_cfg_name"
[ "$_cfg_name" != "AppOpt" ] && remove_cpuset_group "AppOpt"
remove_system_base_subgroups

# 清运行时残留
rm -f "$PID_FILE" "$TRIM_PID_FILE" \
	"${MODDIR}/runtime/.web_token" \
	"${MODDIR}/AppOpt.log" "${MODDIR}/AppOpt.log.1" "${MODDIR}/AppOpt.log.tmp."* \
	"${MODDIR}/runtime/AppOpt.log" "${MODDIR}/runtime/AppOpt.log.1" \
	"${MODDIR}/applist.conf.new" "${MODDIR}/gamelist.prop.new" \
	"${MODDIR}/.volkey.tmp."* \
	"${MODDIR}"/*.bak 2>/dev/null
# 只释放自己持有的锁，不删并发启动者的锁
release_lock
# control 锁只清残留（owner 已死）：无条件 rm -rf 会删掉并发
# control 的锁，致两条开关命令并发改 pm/服务
_cl="${MODDIR}/runtime/.control.lock"
if [ -d "$_cl" ]; then
	_cowner="$(cat "${_cl}/pid" 2>/dev/null)"
	lock_owner_alive "$_cowner" || rm -rf "$_cl" 2>/dev/null
fi

# 守护/看护没停干净如实非零，不假报卸载清理完成
[ "$_stop_ok" = "1" ]
