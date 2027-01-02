#!/system/bin/sh
# service.sh - 开机启动入口（v253 脚本侧小坑修复）
# 1. 模块目录有 disable 文件时不启动，并停掉已运行的守护
# 2. mkdir 原子锁串行化启动决策 + pid 文件 + /proc 身份扫描，防双守护
# 3. 守护输出落盘 AppOpt.log：重启后自动清理一遍，
#    另有轻量守护定期检查：超限原地保留尾部截断，每日定期清理日志
# 注：原版末尾把 core_ctl/min_cpus 拉满到 max_cpus 的整段已删除，
#     不再改动系统 CPU 热插拔下限。
export PATH="${PATH}:/data/adb/magisk:/data/adb/ksu/bin:/data/adb/ap/bin"
case "$0" in
	*/*) MODDIR="${0%/*}" ;;
	*) MODDIR="$(pwd 2>/dev/null)" ;;
esac
case "$MODDIR" in
	/*) ;;
	*) MODDIR="$(cd "$MODDIR" 2>/dev/null && pwd)" ;;
esac
# MODDIR 校验 module.prop id，相对路径误调用不写错目录
if ! grep -q '^id=AppOpt_Jixin[[:space:]]*$' "${MODDIR}/module.prop" 2>/dev/null; then
	MODDIR="/data/adb/modules/AppOpt_Jixin"
fi

mkdir -p "${MODDIR}/runtime" 2>/dev/null
chmod 700 "${MODDIR}/runtime" 2>/dev/null
PID_FILE="${MODDIR}/runtime/AppOpt.pid"
LOG_FILE="${MODDIR}/AppOpt.log"
LOCK_DIR="${MODDIR}/runtime/.service.lock"
TRIM_PID_FILE="${MODDIR}/runtime/.logtrim.pid"
DAEMON_BIN="${MODDIR}/AppOpt"
EBPF_BIN="${MODDIR}/AppOpt-ebpf"

# 日志上限与截断检查间隔（字节/秒），可用环境变量覆盖便于测试
LOG_MAX="${APPOPT_LOG_MAX:-1048576}"
case "$LOG_MAX" in ''|*[!0-9]*) LOG_MAX=1048576 ;; esac
LOG_INTERVAL="${APPOPT_LOG_INTERVAL:-3600}"
case "$LOG_INTERVAL" in ''|*[!0-9]*|0) LOG_INTERVAL=3600 ;; esac
# 日志定期清理间隔（秒，默认每日一次清空 AppOpt.log 与轮转日志）
LOG_CLEAR_INTERVAL="${APPOPT_LOG_CLEAR_INTERVAL:-86400}"
case "$LOG_CLEAR_INTERVAL" in ''|*[!0-9]*|0) LOG_CLEAR_INTERVAL=86400 ;; esac

log_msg() {
	echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] service: $*" >> "$LOG_FILE" 2>/dev/null
	chmod 600 "$LOG_FILE" 2>/dev/null
}

proc_starttime_of() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || { echo ""; return; }
	_rest="${_st##*) }"; _n=0
	for _f in $_rest; do _n=$((_n+1)); [ "$_n" = "20" ] && { echo "$_f"; return; }; done
	echo ""
}
lock_owner_alive() {
	# $1=owner串 pid 或 pid-starttime；pid 复用（starttime 不符）视为已死
	_lpid="${1%%-*}"; _lstart=""
	case "$1" in *-*) _lstart="${1#*-}" ;; esac
	case "$_lpid" in ''|*[!0-9]*) return 1 ;; esac
	[ -d "/proc/$_lpid" ] || return 1
	[ -z "$_lstart" ] && return 0
	[ "$(proc_starttime_of "$_lpid")" = "$_lstart" ]
}
lock_write_owner() {
	echo "$$-$(proc_starttime_of $$)" > "${LOCK_DIR}/pid" 2>/dev/null
}


# 有界读取 cmdline：目标进程在打开后退出的竞态可能让读取卡死，
# 用 timeout 管辖打开+读取（路径作参数传内层 sh）；无 timeout 时回退原读法。
# 结果入 CMD_LINE（以空格分隔），避免 $() 嵌套。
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

# 身份校验：pid 必须是本模块目录下指定二进制的进程。
# exe 指向该路径，或 cmdline 前两个参数之一等于该路径（后者兼容
# 解释器启动的形态），才算自家进程，避免误认/误杀同名进程。
is_our_pid() {
	_pid="$1"
	_bin="$2"
	case "$_pid" in ''|*[!0-9]*) return 1 ;; esac
	[ -d "/proc/${_pid}" ] || return 1
	_exe="$(readlink "/proc/${_pid}/exe" 2>/dev/null)"
	[ "$_exe" = "$_bin" ] && return 0
	cmdline_of "/proc/${_pid}/cmdline" || return 1
	# shellcheck disable=SC2086
	set -- $CMD_LINE
	[ "${1:-}" = "$_bin" ] || [ "${2:-}" = "$_bin" ]
}

# 找自家守护 pid：先看 pid 文件，再全表扫描（comm 预过滤后做身份校验，
# pid 文件丢失时也能认出已运行的守护，不重复启动）。找到时输出 pid。
find_daemon() {
	if [ -f "$PID_FILE" ]; then
		_pid="$(cat "$PID_FILE" 2>/dev/null)"
		if is_our_pid "$_pid" "$DAEMON_BIN"; then
			echo "$_pid"
			return 0
		fi
	fi
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		[ "$_comm" = "AppOpt" ] || continue
		_pid="${_d#/proc/}"
		if is_our_pid "$_pid" "$DAEMON_BIN"; then
			echo "$_pid"
			return 0
		fi
	done
	return 1
}

# 停日志截断守护（cmdline 须含本 service.sh 路径才杀，防 pid 复用误杀）
stop_trimmer() {
	[ -f "$TRIM_PID_FILE" ] || return 0
	_pid="$(cat "$TRIM_PID_FILE" 2>/dev/null)"
	case "$_pid" in ''|*[!0-9]*) rm -f "$TRIM_PID_FILE"; return 0 ;; esac
	if [ -d "/proc/${_pid}" ]; then
		cmdline_of "/proc/${_pid}/cmdline"
		case "$CMD_LINE" in
			*"${MODDIR}/service.sh"*) kill "$_pid" 2>/dev/null ;;
		esac
	fi
	rm -f "$TRIM_PID_FILE"
}

# 停守护：主进程 + eBPF 辅助进程，均经身份校验；先 TERM，超时再 KILL
stop_daemon() {
	# 收集全部自家主守护+eBPF（双守护时停干净）
	_targets=""
	for _d in /proc/[0-9]*; do
		[ -d "$_d" ] || continue
		_comm="$(cat "${_d}/comm" 2>/dev/null)"
		case "$_comm" in
			AppOpt) _bin="$DAEMON_BIN" ;;
			AppOpt-ebpf) _bin="$EBPF_BIN" ;;
			*) continue ;;
		esac
		_pid="${_d#/proc/}"
		if is_our_pid "$_pid" "$_bin"; then
			_targets="${_targets} ${_pid}"
		fi
	done
	_pid="$(find_daemon)"
	case " ${_targets} " in *" ${_pid} "*) ;; *) [ -n "$_pid" ] && _targets="${_targets} ${_pid}" ;; esac
	for _pid in $_targets; do
		kill "$_pid" 2>/dev/null
	done
	_i=0
	while [ "$_i" -lt 15 ]; do
		_alive=""
		for _pid in $_targets; do
			[ -d "/proc/${_pid}" ] && _alive="${_alive} ${_pid}"
		done
		[ -z "$_alive" ] && break
		sleep 0.2
		_i=$((_i + 1))
	done
	for _pid in $_targets; do
		if [ -d "/proc/${_pid}" ] && { is_our_pid "$_pid" "$DAEMON_BIN" || is_our_pid "$_pid" "$EBPF_BIN"; }; then
			kill -9 "$_pid" 2>/dev/null
		fi
	done
	rm -f "$PID_FILE"
	stop_trimmer
}

# 单实例锁：mkdir 原子创建；持有者已死或锁内无 pid 超时则夺锁（防残留死锁）
acquire_lock() {
	# 细粒度等待：持有者正常只占锁约 1 秒（查守护+拉起），
	# 最多等约 5 秒，不再 1 秒一轮干等 30 秒拖慢覆盖安装立即启动
	_tries=0
	while ! mkdir "$LOCK_DIR" 2>/dev/null; do
		_owner="$(cat "${LOCK_DIR}/pid" 2>/dev/null)"
		case "$_owner" in
			''|*[!0-9-]*)
				if [ "$_tries" -ge 5 ]; then
					rm -rf "$LOCK_DIR"
					continue
				fi
				;;
			*)
				if ! lock_owner_alive "$_owner"; then
					rm -rf "$LOCK_DIR"
					continue
				fi
				;;
		esac
		_tries=$((_tries + 1))
		if [ "$_tries" -ge 25 ]; then
			log_msg "等待单实例锁超时（持有者 pid=${_owner}），放弃本次启动"
			return 1
		fi
		sleep 0.2
	done
	lock_write_owner
	return 0
}

release_lock() {
	case "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" in
		"$$"|"$$-"*) rm -rf "$LOCK_DIR" ;;
	esac
}
trap release_lock EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# 日志守护：每小时检查 AppOpt.log，超限原地保留尾部四分之一（上限 256KB）；
# 每日定期清理：清空 AppOpt.log 与 AppOpt.log.1，不等涨大才处理。
# 守护以追加模式写日志，原地截断（不换 inode）不会写出空洞。
# 守护进程消失或模块被禁用时自行退出。
ensure_trimmer() {
	if [ -f "$TRIM_PID_FILE" ]; then
		_pid="$(cat "$TRIM_PID_FILE" 2>/dev/null)"
		case "$_pid" in
			''|*[!0-9]*) ;;
			*)
				if [ -d "/proc/${_pid}" ]; then
					cmdline_of "/proc/${_pid}/cmdline"
					case "$CMD_LINE" in
						*"${MODDIR}/service.sh"*) return 0 ;;
					esac
				fi
				;;
		esac
	fi
	(
		trap - EXIT INT TERM
		trap '' HUP
		_chunk=60
		[ "$LOG_INTERVAL" -lt 60 ] && _chunk="$LOG_INTERVAL"
		[ "$LOG_CLEAR_INTERVAL" -lt "$_chunk" ] && _chunk="$LOG_CLEAR_INTERVAL"
		_elapsed=0
		_clear_elapsed=0
		while :; do
			sleep "$_chunk"
			{ [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; } && break
			_pid="$(cat "$PID_FILE" 2>/dev/null)"
			is_our_pid "$_pid" "$DAEMON_BIN" || break
			_elapsed=$((_elapsed + _chunk))
			_clear_elapsed=$((_clear_elapsed + _chunk))
			if [ "$_clear_elapsed" -ge "$LOG_CLEAR_INTERVAL" ]; then
				_clear_elapsed=0
				_elapsed=0
				# 原地截断不换 inode，守护追加写不会出空洞
				[ -f "$LOG_FILE" ] && : > "$LOG_FILE" 2>/dev/null
				[ -f "${LOG_FILE}.1" ] && : > "${LOG_FILE}.1" 2>/dev/null
				# 清理后写标记行：守护平时无周期日志，空文件易误判停写；
				# 标记同时验证追加写仍正常
				echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] service: 日志已定期清理，后续日志继续写入" >> "$LOG_FILE" 2>/dev/null
				continue
			fi
			[ "$_elapsed" -lt "$LOG_INTERVAL" ] && continue
			_elapsed=0
			[ -f "$LOG_FILE" ] || continue
			_size="$(wc -c < "$LOG_FILE" 2>/dev/null | tr -d " ")"
			case "$_size" in ''|*[!0-9]*) continue ;; esac
			if [ "$_size" -gt "$LOG_MAX" ]; then
				_keep=$((LOG_MAX / 4))
				[ "$_keep" -gt 262144 ] && _keep=262144
				[ "$_keep" -lt 1024 ] && _keep=1024
				_tmp="${LOG_FILE}.tmp.$$"
				if tail -c "$_keep" "$LOG_FILE" > "$_tmp" 2>/dev/null; then
					cat "$_tmp" > "$LOG_FILE" 2>/dev/null
				fi
				rm -f "$_tmp"
			fi
		done
	) >/dev/null 2>&1 &
	echo "$!" > "$TRIM_PID_FILE" 2>/dev/null
}

wait_sys_boot_completed() {
	# 2 秒一查、最多约 30 秒：开机完成即走，不再 9 秒一睡干等
	_i=15
	until [ "$(getprop sys.boot_completed 2>/dev/null)" = "1" ] || [ "$_i" -le 0 ]; do
		_i=$((_i - 1))
		sleep 2
	done
}

cd "$MODDIR" 2>/dev/null || exit 1

# 禁用判定：disable/remove 时不启动，并停掉已运行的守护
if [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; then
	stop_daemon
	log_msg "模块已禁用/待卸载，不启动守护"
	exit 0
fi

wait_sys_boot_completed

acquire_lock || exit 1

# 锁内复查禁用（等待开机期间可能被禁用）
if [ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]; then
	stop_daemon
	log_msg "模块已禁用/待卸载，不启动守护"
	exit 0
fi

# 已有自家守护在跑：认领 pid 文件，不重复启动
_existing="$(find_daemon)"
if [ -n "$_existing" ]; then
	echo "$_existing" > "$PID_FILE" 2>/dev/null
	ensure_trimmer
	log_msg "守护已在运行 pid=${_existing}，跳过重复启动"
	exit 0
fi
rm -f "$PID_FILE"

# 旧日志迁移：runtime/AppOpt.log(.1) 并入模块根目录 AppOpt.log(.1)
for _old_log in "${MODDIR}/runtime/AppOpt.log" "${MODDIR}/runtime/AppOpt.log.1"; do
	[ -f "$_old_log" ] || continue
	_new_log="${MODDIR}/${_old_log##*/}"
	tail -c 262144 "$_old_log" >> "$_new_log" 2>/dev/null && rm -f "$_old_log"
done

# 重启后日志自动清理一遍：启动守护前清空旧日志与轮转日志，
# 本次开机日志从标记行重新记，不带上次残留
[ -f "$LOG_FILE" ] && : > "$LOG_FILE" 2>/dev/null
[ -f "${LOG_FILE}.1" ] && : > "${LOG_FILE}.1" 2>/dev/null
echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] service: 重启后日志已自动清理" >> "$LOG_FILE" 2>/dev/null

if [ ! -x "$DAEMON_BIN" ]; then
	log_msg "守护二进制不存在或不可执行: ${DAEMON_BIN}"
	exit 1
fi

touch "$LOG_FILE" 2>/dev/null; chmod 600 "$LOG_FILE" 2>/dev/null
nohup "$DAEMON_BIN" -w >> "$LOG_FILE" 2>&1 &
_daemon_pid="$!"
echo "$_daemon_pid" > "$PID_FILE" 2>/dev/null

# 启动即退检测：0.2 秒一查、最多约 1 秒，活着就立刻返回不干等
_i=0
while [ "$_i" -lt 5 ]; do
	if ! [ -d "/proc/${_daemon_pid}" ]; then
		log_msg "守护启动后立即退出 pid=${_daemon_pid}，详见上方日志"
		rm -f "$PID_FILE"
		exit 1
	fi
	sleep 0.2; _i=$((_i + 1))
done
if ! is_our_pid "$_daemon_pid" "$DAEMON_BIN"; then
	log_msg "守护启动后立即退出 pid=${_daemon_pid}，详见上方日志"
	rm -f "$PID_FILE"
	exit 1
fi

ensure_trimmer
log_msg "守护已启动 pid=${_daemon_pid}"

# 如需暂停绿厂oiface请将下面一行的#号注释删掉，恢复则将0改成1
# [ -n "$(getprop persist.sys.oiface.enable)" ] && setprop persist.sys.oiface.enable 0

# 如需禁用米系机型joyose请将下面pm命令前的#号删掉
# pm disable-user com.xiaomi.joyose; pm clear com.xiaomi.joyose

exit 0
