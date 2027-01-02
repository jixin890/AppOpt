#!/system/bin/sh
# ============================================================
# Scripts/control.sh - 进程开关精简版（v253，供守护 API 调用）
# 承载守护不便直接做的系统开关：oiface / Joyose / 高通 irqbalance /
# 防杀 ksud / 清理云控。命令与判定口径参考 src252 自有实现精简而来。
#
# 接口约定（守护按此对接）：
#   control.sh brand                 输出 brand=oppo|xiaomi|other 与 soc=qualcomm|mediatek|other
#   control.sh status                一次输出 brand/soc + 四个开关状态 + 云控支持位
#   control.sh oiface    on|off|status
#   control.sh joyose    on|off|status   （别名 joyoseguard）
#   control.sh irqbalance on|off|status  （别名 irq）
#   control.sh ksud      on|off|status   （别名 ksudguard）
#   control.sh cloudclean [cosa] [games] 默认清 6 个智慧服务，
#                                    带 cosa/games 时一并清对应独立项
#   control.sh cloudclean-single cosa|games  单独清一个独立项
#   control.sh restore               卸载恢复（Joyose/irq/oiface 交还系统）
#
# 语义（与 src252 一致，勿反）：
#   oiface on = 启用 oiface 服务；off = 禁用
#   joyose on = 防护开（禁用 JoyoseJobScheduleService 组件）；off = 恢复组件
#   irqbalance on = 防护开（停 msm_irqbalance + 中断固定小核）；off = 恢复服务
#   ksud on = 防护开（卸载 OPLUS 安全守护内核模块）；off = 无动作
#             （内核模块卸载后本开机周期内无法恢复，重启后自然回来）
#   cloudclean = 一次性清理动作，不是开关
#
# 状态与持久化：本脚本无状态，不写设置文件。开关的持久化归守护
# （AppOpt.json），status 一律读真实系统状态（属性/组件/服务/内核模块），
# 不靠设置猜。开机后 ksud/joyose/irqbalance 的防护需守护按保存的
# 开关在开机完成数秒后重新调用 on（src252 为 ksud 延迟 10 秒、
# joyose/irqbalance 延迟 5 秒）；oiface 属性 persist 本身跨重启保留。
# 所有 on/off 均幂等，重复调用安全。
#
# 输出：stdout 每行 key=value 空格分隔；失败输出 error=<码> feature=<名>
#       detail=<说明>。退出码 0=成功 1=失败/不支持 2=用法错误。
# 品牌门控（脚本侧执行前校验，Web 侧显隐另行处理）：
#   oiface/ksud/cloudclean 仅 OPPO/一加/真我；joyose on 仅小米/红米/POCO；
#   irqbalance on 仅高通骁龙（按 SoC 识别）。joyose/irqbalance/ksud 的
#   off 为恢复动作，不做品牌门控（换机/服务消失时也要能关）。
# 模块目录有 disable/remove 文件时拒绝执行动作（restore 除外）。
# ============================================================
export PATH="${PATH}:/data/adb/magisk:/data/adb/ksu/bin:/data/adb/ap/bin"
case "$0" in
	*/*) MODDIR="${0%/*}" ;;
	*) MODDIR="$(pwd 2>/dev/null)" ;;
esac
case "$MODDIR" in
	/*) ;;
	*) MODDIR="$(cd "$MODDIR" 2>/dev/null && pwd)" ;;
esac
[ -n "$MODDIR" ] || MODDIR="/data/adb/modules/AppOpt_Jixin/Scripts"
MODDIR="${MODDIR%/Scripts}"
if ! grep -q '^id=AppOpt_Jixin[[:space:]]*$' "${MODDIR}/module.prop" 2>/dev/null; then
	MODDIR="/data/adb/modules/AppOpt_Jixin"
fi
mkdir -p "${MODDIR}/runtime" 2>/dev/null
chmod 700 "${MODDIR}/runtime" 2>/dev/null
LOG_FILE="${MODDIR}/AppOpt.log"
LOCK_DIR="${MODDIR}/runtime/.control.lock"
# 以下环境变量仅供沙箱测试注入假路径，生产不设
PROC_MODULES="${APPOPT_PROC_MODULES:-/proc/modules}"
IRQ_ROOT="${APPOPT_IRQ_ROOT:-/proc/irq}"
SYS_CPU="${APPOPT_SYS_CPU:-/sys/devices/system/cpu}"

log_msg() {
	echo "[$(date '+%Y-%m-%d %H:%M:%S' 2>/dev/null)] [control] $*" >> "$LOG_FILE" 2>/dev/null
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


err() {
	# $1=error码 $2=feature $3=detail
	printf 'error=%s feature=%s detail=%s\n' "$1" "$2" "$3"
	return 1
}

# ---------- 品牌 / SoC 识别（与 src252 同口径） ----------
BRAND_GROUP=""
brand_group() {
	[ -n "$BRAND_GROUP" ] && return
	_hay="$(getprop ro.product.brand 2>/dev/null) $(getprop ro.product.manufacturer 2>/dev/null) $(getprop ro.product.vendor.brand 2>/dev/null) $(getprop ro.product.vendor.manufacturer 2>/dev/null) $(getprop ro.product.odm.brand 2>/dev/null) $(getprop ro.product.odm.manufacturer 2>/dev/null)"
	_hay="$(printf '%s' "$_hay" | tr '[:upper:]' '[:lower:]')"
	case "$_hay" in
		*oppo*|*oneplus*|*realme*) BRAND_GROUP="oppo"; return ;;
		*xiaomi*|*redmi*|*poco*) BRAND_GROUP="xiaomi"; return ;;
	esac
	# 刷机包/GSI 可能改写 brand，用系统只读属性兜底
	if [ -n "$(getprop ro.build.version.oplusrom.display 2>/dev/null)" ] || \
	   [ -n "$(getprop ro.build.version.oplusrom 2>/dev/null)" ] || \
	   [ -n "$(getprop ro.oplus.version 2>/dev/null)" ] || \
	   [ -n "$(getprop ro.oplus.image.my_bigball.version 2>/dev/null)" ]; then
		BRAND_GROUP="oppo"; return
	fi
	if [ -n "$(getprop ro.miui.ui.version.name 2>/dev/null)" ] || \
	   [ -n "$(getprop ro.miui.version 2>/dev/null)" ]; then
		BRAND_GROUP="xiaomi"; return
	fi
	BRAND_GROUP="other"
}

SOC_GROUP=""
soc_group() {
	[ -n "$SOC_GROUP" ] && return
	_hay=" $(getprop ro.soc.manufacturer 2>/dev/null) $(getprop ro.board.platform 2>/dev/null) $(getprop ro.hardware 2>/dev/null) $(getprop ro.soc.model 2>/dev/null) "
	_hay="$(printf '%s' "$_hay" | tr '[:upper:]' '[:lower:]')"
	case "$_hay" in
		*mediatek*|*dimensity*|*" mt"[0-9]*) SOC_GROUP="mediatek"; return ;;
		*qualcomm*|*" qti "*|*qcom*|*snapdragon*) SOC_GROUP="qualcomm"; return ;;
	esac
	SOC_GROUP="other"
}

# ---------- 单实例锁（串行化 pm/rmmod/服务启停等写操作） ----------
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
lock_try_create() {
	mkdir "$LOCK_DIR" 2>/dev/null || return 1
	_my_owner="$$-$(proc_starttime_of $$)"
	echo "$_my_owner" > "${LOCK_DIR}/pid" 2>/dev/null
	[ "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" = "$_my_owner" ]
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
		[ "$_tries" -ge 60 ] && return 1
		sleep 1
	done
}
release_lock() {
	# mv 搬走再验 owner，防校验与删除之间锁被夺重建时误删新锁
	_trash="${LOCK_DIR}.rel.$$"
	rm -rf "$_trash" 2>/dev/null
	mv "$LOCK_DIR" "$_trash" 2>/dev/null || return 0
	case "$(cat "${_trash}/pid" 2>/dev/null)" in
		"$$"|"$$-"*) rm -rf "$_trash" 2>/dev/null ;;
		*)
			[ -d "$LOCK_DIR" ] || mv "$_trash" "$LOCK_DIR" 2>/dev/null
			rm -rf "$_trash" 2>/dev/null
			;;
	esac
}
LOCK_HELD=0
lock_or_err() {
	# $1=feature $2=check_blocked 时锁后复查禁用（等锁期间模块
	# 可能被禁用/待卸载，锁前检查挡不住；restore 不传此参）
	if acquire_lock; then
		if [ "$2" = "check_blocked" ] && module_blocked; then
			release_lock
			LOCK_HELD=0
			err blocked "$1" "module_disabled_or_remove"
			return 1
		fi
		LOCK_HELD=1
		trap release_lock EXIT
		trap 'exit 130' INT
		trap 'exit 143' TERM
		return 0
	fi
	err busy "$1" "另一开关操作进行中"
}
module_blocked() {
	[ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]
}

# ---------- oiface（仅 OPPO/一加/真我） ----------
oiface_supported() {
	[ -n "$(getprop persist.sys.oiface.enable 2>/dev/null)" ] && return 0
	[ -n "$(getprop init.svc.oiface 2>/dev/null)" ] && return 0
	[ -n "$(getprop init.svc.vendor.oiface 2>/dev/null)" ] && return 0
	[ -x /system/bin/oiface ] && return 0
	[ -x /vendor/bin/oiface ] && return 0
	return 1
}
oiface_svc_name() {
	if [ -n "$(getprop init.svc.oiface 2>/dev/null)" ]; then printf 'oiface'
	elif [ -n "$(getprop init.svc.vendor.oiface 2>/dev/null)" ]; then printf 'vendor.oiface'
	else printf 'oiface'; fi
}
oiface_svc_state() {
	_s1="$(getprop init.svc.oiface 2>/dev/null)"
	_s2="$(getprop init.svc.vendor.oiface 2>/dev/null)"
	if [ "$_s1" = "running" ] || [ "$_s2" = "running" ]; then printf 'running'
	elif [ -n "$_s1" ]; then printf '%s' "$_s1"
	elif [ -n "$_s2" ]; then printf '%s' "$_s2"
	else printf 'unknown'; fi
}
oiface_svc_known() {
	[ -n "$(getprop init.svc.oiface 2>/dev/null)" ] || \
	[ -n "$(getprop init.svc.vendor.oiface 2>/dev/null)" ]
}
oiface_prop() { getprop persist.sys.oiface.enable 2>/dev/null; }
oiface_prop_on() { case "$(oiface_prop)" in 1|2) return 0 ;; *) return 1 ;; esac; }
oiface_running() {
	pgrep -x oiface >/dev/null 2>&1 && return 0
	[ -n "$(pidof oiface 2>/dev/null)" ] && return 0
	pgrep -f "(system|vendor|system_ext|odm|product)/bin/oiface" >/dev/null 2>&1 && return 0
	[ "$(oiface_svc_state)" = "running" ] && return 0
	return 1
}
# 写 persist 属性并回读校验，resetprop 失败时 setprop 兜底；$1=on|off
oiface_set_prop() {
	if [ "$1" = "on" ]; then
		resetprop persist.sys.oiface.enable 2 2>/dev/null; oiface_prop_on && return 0
		setprop persist.sys.oiface.enable 2 2>/dev/null; oiface_prop_on && return 0
		resetprop persist.sys.oiface.enable 1 2>/dev/null; oiface_prop_on && return 0
		setprop persist.sys.oiface.enable 1 2>/dev/null; oiface_prop_on && return 0
		return 1
	fi
	resetprop persist.sys.oiface.enable 0 2>/dev/null
	[ "$(oiface_prop)" = "0" ] && return 0
	setprop persist.sys.oiface.enable 0 2>/dev/null
	[ "$(oiface_prop)" = "0" ]
}
oiface_ctl() {
	# $1=start|stop $2=服务名
	if [ "$1" = "start" ]; then
		start "$2" 2>/dev/null || setprop ctl.start "$2" 2>/dev/null
	else
		stop "$2" 2>/dev/null || setprop ctl.stop "$2" 2>/dev/null
	fi
}
oiface_status() {
	brand_group
	if [ "$BRAND_GROUP" != "oppo" ]; then
		printf 'oiface supported=0 brand=%s reason=brand\n' "$BRAND_GROUP"
		return 0
	fi
	if ! oiface_supported; then
		printf 'oiface supported=0 brand=%s reason=nosupport\n' "$BRAND_GROUP"
		return 0
	fi
	_prop="$(oiface_prop)"
	if oiface_running; then _run=1; else _run=0; fi
	case "$_prop" in
		0) _en=0 ;;
		1|2) _en=1 ;;
		*) _en="$_run" ;;
	esac
	printf 'oiface supported=1 brand=%s enabled=%s running=%s prop=%s\n' \
		"$BRAND_GROUP" "$_en" "$_run" "${_prop:-none}"
}
oiface_set() {
	# $1=on|off；off 为恢复动作不做品牌门控（品牌误判也能恢复）
	brand_group
	if [ "$1" = "on" ] && [ "$BRAND_GROUP" != "oppo" ]; then
		err unsupported oiface "brand=${BRAND_GROUP}"; return 1
	fi
	if ! oiface_supported; then
		[ "$1" = "off" ] && { oiface_status; return 0; }
		err unsupported oiface "nosupport"; return 1
	fi
	_prev_prop="$(oiface_prop)"
	if [ "$1" = "on" ]; then
		if oiface_running && oiface_prop_on; then
			oiface_status; return 0
		fi
		if ! oiface_set_prop on; then
			err failed oiface "prop_write prop=$(oiface_prop) svc=$(oiface_svc_state)"; return 1
		fi
		_svc="$(oiface_svc_name)"
		oiface_ctl start "$_svc"
		_i=0
		while [ "$_i" -lt 30 ]; do
			oiface_running && { log_msg "oiface on svc=${_svc}"; oiface_status; return 0; }
			sleep 0.2 2>/dev/null || sleep 1
			_i=$((_i + 1))
			case "$_i" in
				10|20)
					oiface_ctl start "$_svc"
					if ! oiface_svc_known; then
						if [ "$_svc" = "oiface" ]; then oiface_ctl start vendor.oiface
						else oiface_ctl start oiface; fi
					fi
					;;
			esac
		done
			# 服务没起来回滚 prop，不留半状态
		case "$_prev_prop" in 0) oiface_set_prop off ;; esac
		err failed oiface "not_running prop=$(oiface_prop) svc=$(oiface_svc_state) name=${_svc}"
		return 1
	fi
	if ! oiface_running && [ "$(oiface_prop)" = "0" ]; then
		oiface_status; return 0
	fi
	if ! oiface_set_prop off; then
		err failed oiface "prop_write prop=$(oiface_prop) svc=$(oiface_svc_state)"; return 1
	fi
	_svc="$(oiface_svc_name)"
	oiface_ctl stop "$_svc"
	_i=0
	while [ "$_i" -lt 30 ]; do
		oiface_running || { log_msg "oiface off svc=${_svc}"; oiface_status; return 0; }
		sleep 0.2 2>/dev/null || sleep 1
		_i=$((_i + 1))
		case "$_i" in
			10|20)
				oiface_ctl stop "$_svc"
				if ! oiface_svc_known; then
					if [ "$_svc" = "oiface" ]; then oiface_ctl stop vendor.oiface
					else oiface_ctl stop oiface; fi
				fi
				;;
		esac
	done
	case "$_prev_prop" in 1|2) oiface_set_prop on ;; esac
	err failed oiface "still_running prop=$(oiface_prop) svc=$(oiface_svc_state) name=${_svc}"
	return 1
}

# ---------- Joyose（防护开=禁用 JoyoseJobScheduleService） ----------
JOYOSE_COMP="com.xiaomi.joyose/com.xiaomi.joyose.JoyoseJobScheduleService"
joyose_comp_state() {
	# disabled / enabled / absent，解析 dumpsys 的 disabledComponents 段
	_st="$(dumpsys package com.xiaomi.joyose 2>/dev/null | awk '
		/Unable to find package/ { print "absent"; done=1; exit }
		/disabledComponents:/ { f=1; next }
		f && /JoyoseJobScheduleService/ { print "disabled"; done=1; exit }
		f && /^[[:space:]]*[A-Za-z]+:/ { print "enabled"; done=1; exit }
		END { if (!done) print (NR==0 ? "absent" : "enabled") }
	')"
	printf '%s' "${_st:-absent}"
}
joyose_pm() {
	# $1=disable|enable；pm 退出码不可靠，以输出 new state 为准
	_out="$(pm "$1" --user 0 "$JOYOSE_COMP" 2>&1)"
	_rc=$?
	log_msg "joyose pm $1 rc=${_rc} ${_out}"
	case "$_out" in
		*"new state: $1"*) return 0 ;;
		*"new state: disabled"*) [ "$1" = "disable" ] && return 0 ;;
		*"new state: enabled"*) [ "$1" = "enable" ] && return 0 ;;
	esac
	err failed joyose "pm_$1 rc=${_rc} ${_out}"
	return 1
}
joyose_status() {
	brand_group
	_comp="$(joyose_comp_state)"
	case "$_comp" in
		disabled) _guard=on; _sup=1 ;;
		enabled) _guard=off; _sup=1 ;;
		*) _guard=off; _sup=0 ;;
	esac
	[ "$BRAND_GROUP" != "xiaomi" ] && _sup=0
	printf 'joyose supported=%s brand=%s guard=%s component=%s\n' \
		"$_sup" "$BRAND_GROUP" "$_guard" "$_comp"
}
joyose_set() {
	# $1=on|off
	brand_group
	if [ "$1" = "on" ]; then
		if [ "$BRAND_GROUP" != "xiaomi" ]; then
			err unsupported joyose "brand=${BRAND_GROUP}"; return 1
		fi
		if [ "$(joyose_comp_state)" = "absent" ]; then
			err unsupported joyose "package_absent"; return 1
		fi
		joyose_pm disable || return 1
		if [ "$(joyose_comp_state)" != "disabled" ]; then
			err failed joyose "readback component=$(joyose_comp_state)"; return 1
		fi
		joyose_status; return 0
	fi
	# off 为恢复动作不做品牌门控；组件不存在/已启用直接成功
	case "$(joyose_comp_state)" in
		absent|enabled) joyose_status; return 0 ;;
	esac
	joyose_pm enable || return 1
	if [ "$(joyose_comp_state)" != "enabled" ]; then
		err failed joyose "readback component=$(joyose_comp_state)"; return 1
	fi
	joyose_status
}

# ---------- 高通 irqbalance（防护开=停服务+中断固定小核） ----------
irq_svc() {
	for _s in msm_irqbalance vendor.msm_irqbalance irqbalance vendor.irqbalance; do
		if [ -n "$(getprop "init.svc.$_s" 2>/dev/null)" ]; then
			printf '%s' "$_s"; return
		fi
	done
}
irq_state() {
	# $1=服务名；running/stopped/absent
	[ -n "$1" ] || { printf 'absent'; return; }
	_st="$(getprop "init.svc.$1" 2>/dev/null)"
	case "$_st" in
		running) printf 'running' ;;
		"") printf 'absent' ;;
		*) printf 'stopped' ;;
	esac
}
irq_svc_ctl() {
	# $1=stop|start $2=服务名，轮询确认约 2 秒
	setprop "ctl.$1" "$2" 2>/dev/null
	_want="stopped"; [ "$1" = "start" ] && _want="running"
	_i=0
	while [ "$_i" -lt 10 ]; do
		[ "$(irq_state "$2")" = "$_want" ] && return 0
		sleep 0.2 2>/dev/null || sleep 1
		_i=$((_i + 1))
	done
	[ "$(irq_state "$2")" = "$_want" ]
}
# 小核范围：最低频 cpufreq policy 的 related_cpus，读不到回退 0
ecore_list() {
	_best_freq=""; _best_cpus=""
	for _p in "${SYS_CPU}"/cpufreq/policy*; do
		[ -d "$_p" ] || continue
		_cpus="$(cat "${_p}/related_cpus" 2>/dev/null)"
		_freq="$(cat "${_p}/cpuinfo_max_freq" 2>/dev/null)"
		case "$_freq" in ''|*[!0-9]*|0) continue ;; esac
		[ -n "$_cpus" ] || continue
		if [ -z "$_best_freq" ] || [ "$_freq" -lt "$_best_freq" ]; then
			_best_freq="$_freq"; _best_cpus="$_cpus"
		fi
	done
	if [ -n "$_best_cpus" ]; then
		printf '%s' "$_best_cpus" | tr ' ' ','
	else
		printf '0'
	fi
}
irq_pin_ecore() {
	_e="$(ecore_list)"
	case "$_e" in ''|*[!0-9,-]*) _e="0" ;; esac
	_ok=0; _skip=0
	# 记录原亲和性供 off 恢复（同开机周期已有记录不覆盖；
	# 跨开机旧记录作废重记：重启后亲和性已回系统默认，
	# 旧值可能已不是当前默认，拿它恢复会写错）
	_orig="${MODDIR}/runtime/irq_orig"
	_boot_id="$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)"
	if [ -f "$_orig" ] && [ -n "$_boot_id" ]; then
		_orig_boot="$(sed -n 's/^#boot=//p' "$_orig" 2>/dev/null | head -n 1)"
		if [ -n "$_orig_boot" ] && [ "$_orig_boot" != "$_boot_id" ]; then
			rm -f "$_orig" 2>/dev/null
		fi
	fi
	if [ ! -f "$_orig" ]; then
		: > "$_orig" 2>/dev/null
		[ -n "$_boot_id" ] && echo "#boot=${_boot_id}" >> "$_orig" 2>/dev/null
	fi
	for _d in "${IRQ_ROOT}"/[0-9]*; do
		[ -d "$_d" ] || continue
		_n="${_d##*/}"
		grep -q "^${_n}=" "$_orig" 2>/dev/null || \
			echo "${_n}=$(cat "${_d}/smp_affinity_list" 2>/dev/null)" >> "$_orig" 2>/dev/null
		if printf '%s' "$_e" > "${_d}/smp_affinity_list" 2>/dev/null; then
			_ok=$((_ok + 1))
		else
			_skip=$((_skip + 1))
		fi
	done
	printf 'pinned=%s skipped=%s ecore=%s' "$_ok" "$_skip" "$_e"
}
irq_unpin() {
	_orig="${MODDIR}/runtime/irq_orig"
	[ -f "$_orig" ] || return 0
	while IFS='=' read -r _n _v; do
		case "$_n" in ''|*[!0-9]*) continue ;; esac
		case "$_v" in ''|*[!0-9,-]*) continue ;; esac
		printf '%s' "$_v" > "${IRQ_ROOT}/${_n}/smp_affinity_list" 2>/dev/null
	done < "$_orig"
	rm -f "$_orig" 2>/dev/null
}
irqbalance_status() {
	soc_group
	_svc="$(irq_svc)"
	_state="$(irq_state "$_svc")"
	if [ "$SOC_GROUP" != "qualcomm" ] || [ -z "$_svc" ]; then
		_sup=0
	else
		_sup=1
	fi
	_guard=off
	[ "$_sup" = "1" ] && [ "$_state" = "stopped" ] && _guard=on
	printf 'irqbalance supported=%s soc=%s guard=%s svc=%s state=%s\n' \
		"$_sup" "$SOC_GROUP" "$_guard" "${_svc:-none}" "$_state"
}
irqbalance_set() {
	# $1=on|off
	if [ "$1" = "off" ]; then
		# 恢复动作不做 SoC 门控；先解除中断 pin 再启服务
		irq_unpin
		_svc="$(irq_svc)"
		if [ -n "$_svc" ] && [ "$(irq_state "$_svc")" != "running" ]; then
			if ! irq_svc_ctl start "$_svc"; then
				err failed irqbalance "start svc=${_svc} state=$(irq_state "$_svc")"; return 1
			fi
			log_msg "irqbalance off start ${_svc}"
		fi
		irqbalance_status; return 0
	fi
	soc_group
	if [ "$SOC_GROUP" != "qualcomm" ]; then
		err unsupported irqbalance "soc=${SOC_GROUP}"; return 1
	fi
	_svc="$(irq_svc)"
	if [ -z "$_svc" ]; then
		err unsupported irqbalance "service_absent"; return 1
	fi
	if ! irq_svc_ctl stop "$_svc"; then
		err failed irqbalance "stop svc=${_svc} state=$(irq_state "$_svc")"; return 1
	fi
	_pin="$(irq_pin_ecore)"
	case "$_pin" in
		pinned=0\ skipped=[1-9]*|*skipped=[1-9]*)
			# 回滚：解除已 pin 的中断并重启服务，不留半状态
			# （服务停了+中断半 pin，关开关也恢复不干净）
			log_msg "irqbalance on pin failed, rollback ${_pin}"
			irq_unpin
			irq_svc_ctl start "$_svc"
			err failed irqbalance "pin_failed_rolled_back ${_pin}"; return 1 ;;
	esac
	log_msg "irqbalance on stop ${_svc} ${_pin}"
	printf 'irqbalance supported=1 soc=%s guard=on svc=%s state=stopped %s\n' \
		"$SOC_GROUP" "$_svc" "$_pin"
}

# ---------- 防杀 ksud（防护开=卸载 OPLUS 安全守护内核模块） ----------
ksud_mod_state() {
	grep -q "^$1 " "$PROC_MODULES" 2>/dev/null && printf 'loaded' || printf 'absent'
}
ksud_status() {
	brand_group
	_new="$(ksud_mod_state oplus_secure_guard_new)"
	_common="$(ksud_mod_state oplus_secure_common)"
	# 无安全守护模块的 OPPO 机不报 supported，避免假生效
	if [ "$BRAND_GROUP" != "oppo" ]; then
		_sup=0
	elif [ "$_new" = "absent" ] && [ "$_common" = "absent" ]; then
		_sup=0
	else
		_sup=1
	fi
	_applied=0
	[ "$_new" = "absent" ] && [ "$_common" = "absent" ] && _applied=1
	printf 'ksud supported=%s brand=%s applied=%s mod_new=%s mod_common=%s\n' \
		"$_sup" "$BRAND_GROUP" "$_applied" "$_new" "$_common"
}
ksud_set() {
	# $1=on|off；off 无动作（模块卸载后重启才回来），不做品牌门控
	if [ "$1" = "off" ]; then
		ksud_status; return 0
	fi
	brand_group
	if [ "$BRAND_GROUP" != "oppo" ]; then
		err unsupported ksud "brand=${BRAND_GROUP}"; return 1
	fi
	if [ "$(ksud_mod_state oplus_secure_guard_new)" = "absent" ] && \
	   [ "$(ksud_mod_state oplus_secure_common)" = "absent" ]; then
		# 幂等：模块已不在（已卸载过/本机无此模块）即目标状态，
		# 重复开/开机 apply 不再报错假失败
		log_msg "ksud on already absent (idempotent)"
		ksud_status; return 0
	fi
	_fail=0
	for _m in oplus_secure_guard_new oplus_secure_common; do
		[ "$(ksud_mod_state "$_m")" = "absent" ] && continue
		rmmod "$_m" 2>/dev/null
		_i=0
		while [ "$_i" -lt 5 ] && [ "$(ksud_mod_state "$_m")" != "absent" ]; do
			sleep 0.2 2>/dev/null || sleep 1
			_i=$((_i + 1))
		done
		[ "$(ksud_mod_state "$_m")" != "absent" ] && rmmod "$_m" 2>/dev/null
		log_msg "ksud rmmod ${_m} -> $(ksud_mod_state "$_m")"
		[ "$(ksud_mod_state "$_m")" != "absent" ] && _fail=1
	done
	if [ "$_fail" = "1" ]; then
		err failed ksud "mod_new=$(ksud_mod_state oplus_secure_guard_new) mod_common=$(ksud_mod_state oplus_secure_common)"
		return 1
	fi
	ksud_status
}

# ---------- 清理云控（仅 OPPO/一加/真我） ----------
# 默认 6 个智慧服务；独立项 cosa/games 默认不参与一键清理
CLOUD_TARGETS="com.oplus.pantanal.ums com.oplus.metis com.oplus.aiwidgets com.oplus.deepthinker com.coloros.sceneservice com.oplus.acc.gac"
cloud_clean_pkg() {
	# $1=包名 $2=1 时先还原系统更新（游戏助手）；输出一行结果，成功返回 0
	_pkg="$1"
	if ! pm path "$_pkg" 2>/dev/null | grep -q '^package:'; then
		printf 'cloudclean pkg=%s result=absent\n' "$_pkg"
		return 2
	fi
	_updated=0
	if [ "$2" = "1" ]; then
		_uo="$(pm uninstall-system-updates "$_pkg" 2>&1)"
		case "$_uo" in
			*Success*) _updated=1 ;;
			*) log_msg "cloudclean ${_pkg} uninstall-system-updates failed: ${_uo}" ;;
		esac
	fi
	_out="$(pm clear "$_pkg" 2>&1)"
	case "$_out" in
		*Success*)
			printf 'cloudclean pkg=%s result=cleared updated=%s\n' "$_pkg" "$_updated"
			log_msg "cloudclean ${_pkg} cleared updated=${_updated}"
			return 0
			;;
	esac
	printf 'cloudclean pkg=%s result=failed updated=%s\n' "$_pkg" "$_updated"
	log_msg "cloudclean ${_pkg} failed: ${_out}"
	return 1
}
cloudclean_cmd() {
	# 参数可含 cosa/games 表示一并清独立项
	brand_group
	if [ "$BRAND_GROUP" != "oppo" ]; then
		err unsupported cloudclean "brand=${BRAND_GROUP}"; return 1
	fi
	_include_cosa=0; _include_games=0
	for _a in "$@"; do
		case "$_a" in
			cosa) _include_cosa=1 ;;
			games) _include_games=1 ;;
			*) err usage cloudclean "unknown_arg=${_a}"; return 2 ;;
		esac
	done
	_done=0; _failed=0; _total=0
	for _pkg in $CLOUD_TARGETS; do
		_total=$((_total + 1))
		cloud_clean_pkg "$_pkg" 0
		case "$?" in
			0) _done=$((_done + 1)) ;;
			1) _failed=$((_failed + 1)) ;;
		esac
	done
	if [ "$_include_cosa" = "1" ]; then
		_total=$((_total + 1))
		cloud_clean_pkg com.oplus.cosa 0
		case "$?" in
			0) _done=$((_done + 1)) ;;
			1) _failed=$((_failed + 1)) ;;
		esac
	fi
	if [ "$_include_games" = "1" ]; then
		_total=$((_total + 1))
		cloud_clean_pkg com.oplus.games 1
		case "$?" in
			0) _done=$((_done + 1)) ;;
			1) _failed=$((_failed + 1)) ;;
		esac
	fi
	printf 'cloudclean done=%s failed=%s total=%s\n' "$_done" "$_failed" "$_total"
	[ "$_failed" -eq 0 ] && [ "$_done" -gt 0 ]
}
cloudclean_single_cmd() {
	brand_group
	if [ "$BRAND_GROUP" != "oppo" ]; then
		err unsupported cloudclean "brand=${BRAND_GROUP}"; return 1
	fi
	case "$1" in
		cosa) cloud_clean_pkg com.oplus.cosa 0 ;;
		games) cloud_clean_pkg com.oplus.games 1 ;;
		*) err usage cloudclean "unknown_target=${1:-}"; return 2 ;;
	esac
	_rc=$?
	[ "$_rc" = "2" ] && return 1
	return "$_rc"
}

# ---------- 卸载恢复 ----------
json_bool() {
	grep -Eq "\"$1\"[[:space:]]*:[[:space:]]*true" "${MODDIR}/AppOpt.json" 2>/dev/null
}
restore_cmd() {
	# 只恢复本模块改过的项（以 AppOpt.json 开关为准），不改用户/系统原状态；
	# 逐项回读，失败如实报错不假报 ok。
	_fail=0
	if json_bool joyose_guard; then
		joyose_set off >/dev/null 2>&1 || _fail=1
	fi
	if json_bool irqbalance_guard; then
		irqbalance_set off >/dev/null 2>&1 || _fail=1
	fi
	brand_group
	if grep -Eq '"oiface"[[:space:]]*:[[:space:]]*false' "${MODDIR}/AppOpt.json" 2>/dev/null \
	   && [ "$BRAND_GROUP" = "oppo" ] && oiface_supported && [ "$(oiface_prop)" = "0" ]; then
		_def="$(grep -E '^persist\.sys\.oiface\.enable=' /system_ext/etc/build.prop 2>/dev/null | cut -d= -f2 | head -n 1)"
		case "$_def" in 1|2) ;; *) _def=2 ;; esac
		resetprop persist.sys.oiface.enable "$_def" 2>/dev/null || \
			setprop persist.sys.oiface.enable "$_def" 2>/dev/null
		oiface_ctl start "$(oiface_svc_name)"
		oiface_prop_on || _fail=1
	fi
	log_msg "restore done fail=${_fail}"
	if [ "$_fail" = "1" ]; then
		printf 'restore result=failed\n'
		return 1
	fi
	printf 'restore result=ok\n'
	return 0
}

usage() {
	printf '%s\n' \
		"usage: control.sh brand|status|restore" \
		"       control.sh oiface|joyose|irqbalance|ksud on|off|status" \
		"       control.sh cloudclean [cosa] [games]" \
		"       control.sh cloudclean-single cosa|games" >&2
	return 2
}

cmd="$1"
[ $# -gt 0 ] && shift
case "$cmd" in
	brand)
		brand_group; soc_group
		printf 'brand=%s\nsoc=%s\n' "$BRAND_GROUP" "$SOC_GROUP"
		;;
	status)
		brand_group; soc_group
		printf 'brand=%s soc=%s\n' "$BRAND_GROUP" "$SOC_GROUP"
		oiface_status
		joyose_status
		irqbalance_status
		ksud_status
		if [ "$BRAND_GROUP" = "oppo" ]; then
			printf 'cloudclean supported=1 brand=%s\n' "$BRAND_GROUP"
		else
			printf 'cloudclean supported=0 brand=%s reason=brand\n' "$BRAND_GROUP"
		fi
		;;
	oiface|joyose|joyoseguard|irqbalance|irq|ksud|ksudguard)
		case "$cmd" in
			joyoseguard) cmd=joyose ;;
			irq) cmd=irqbalance ;;
			ksudguard) cmd=ksud ;;
		esac
		[ $# -gt 1 ] && { usage; exit 2; }
		case "$1" in
			status|"") "${cmd}_status" ;;
			on|off)
				if module_blocked; then
					err blocked "$cmd" "module_disabled_or_remove"; exit 1
				fi
				lock_or_err "$cmd" check_blocked || exit 1
				"${cmd}_set" "$1"
				exit $?
				;;
			*) usage; exit 2 ;;
		esac
		;;
	cloudclean|cloudclean-single)
		if module_blocked; then
			err blocked cloudclean "module_disabled_or_remove"; exit 1
		fi
		lock_or_err cloudclean check_blocked || exit 1
		if [ "$cmd" = "cloudclean" ]; then
			cloudclean_cmd "$@"
		else
			cloudclean_single_cmd "$1"
		fi
		exit $?
		;;
	restore)
		lock_or_err restore || exit 1
		restore_cmd
		exit $?
		;;
	*)
		usage
		exit 2
		;;
esac
