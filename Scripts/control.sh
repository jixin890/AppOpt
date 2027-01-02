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
#       detail=<说明>，detail 一律无空格（守护按空格切分，含空格会被截断）。
#       退出码 0=成功 1=失败/不支持/探测未知 2=用法错误。
#       探测失败（dumpsys 出错、/proc/modules 不可读、getprop/pm 缺失）报
#       unknown 且 supported=0，不把未知误判成 absent/enabled。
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
BOOT_ID_FILE="${APPOPT_BOOT_ID_FILE:-/proc/sys/kernel/random/boot_id}"
PROC_STAT_FILE="${APPOPT_PROC_STAT_FILE:-/proc/stat}"
BUILD_PROP_PATHS="${APPOPT_BUILD_PROP_PATHS:-/system_ext/etc/build.prop:/system/system_ext/etc/build.prop:/product/etc/build.prop:/system/product/etc/build.prop:/vendor/build.prop:/odm/etc/build.prop:/system/build.prop}"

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
proc_is_zombie() {
	_st=""; IFS= read -r _st < "/proc/$1/stat" 2>/dev/null || return 1
	_rest="${_st##*) }"
	[ "${_rest%% *}" = "Z" ]
}
# 外部命令限时：pm/dumpsys/rmmod/resetprop 卡在 binder/内核时，
# 无限等会耗尽守护 60 秒超时；守护杀掉本脚本后子进程变孤儿继续
# 跑、锁被夺后下一条命令与它并发。限时杀子进程并如实报失败。
run_bounded() {
	_secs="$1"; shift
	if command -v timeout >/dev/null 2>&1; then
		timeout -k 2 "$_secs" "$@"
	else
		"$@"
	fi
}
getprop_bounded() { run_bounded 2 getprop "$1" 2>/dev/null; }
lock_owner_alive() {
	# $1=owner串 pid 或 pid-starttime；pid 复用（starttime 不符）视为已死
	_lpid="${1%%-*}"; _lstart=""
	case "$1" in *-*) _lstart="${1#*-}" ;; esac
	case "$_lpid" in ''|*[!0-9]*) return 1 ;; esac
	{ [ ! -d "/proc/$_lpid" ] || proc_is_zombie "$_lpid"; } && return 1
	[ -z "$_lstart" ] && return 0
	[ "$(proc_starttime_of "$_lpid")" = "$_lstart" ]
}


err() {
	# $1=error码 $2=feature $3=detail；detail 强制去空格/换行，
	# 守护 parse_kv_line 按空格切分，含空格的 detail 会被截断
	_detail="$(printf '%s' "$3" | tr ' \t\r\n' '____')"
	printf 'error=%s feature=%s detail=%s\n' "$1" "$2" "${_detail:-unknown}"
	return 1
}

# ---------- 品牌 / SoC 识别（与 src252 同口径） ----------
BRAND_GROUP=""
brand_group() {
	[ -n "$BRAND_GROUP" ] && return
	if ! command -v getprop >/dev/null 2>&1; then
		BRAND_GROUP="unknown"; return
	fi
	_hay="$(getprop_bounded ro.product.brand 2>/dev/null) $(getprop_bounded ro.product.manufacturer 2>/dev/null) $(getprop_bounded ro.product.vendor.brand 2>/dev/null) $(getprop_bounded ro.product.vendor.manufacturer 2>/dev/null) $(getprop_bounded ro.product.odm.brand 2>/dev/null) $(getprop_bounded ro.product.odm.manufacturer 2>/dev/null)"
	_hay="$(printf '%s' "$_hay" | tr '[:upper:]' '[:lower:]')"
	case "$_hay" in
		*oppo*|*oneplus*|*realme*) BRAND_GROUP="oppo"; return ;;
		*xiaomi*|*redmi*|*poco*) BRAND_GROUP="xiaomi"; return ;;
	esac
	# 刷机包/GSI 可能改写 brand，用系统只读属性兜底
	if [ -n "$(getprop_bounded ro.build.version.oplusrom.display 2>/dev/null)" ] || \
	   [ -n "$(getprop_bounded ro.build.version.oplusrom 2>/dev/null)" ] || \
	   [ -n "$(getprop_bounded ro.oplus.version 2>/dev/null)" ] || \
	   [ -n "$(getprop_bounded ro.oplus.image.my_bigball.version 2>/dev/null)" ]; then
		BRAND_GROUP="oppo"; return
	fi
	if [ -n "$(getprop_bounded ro.miui.ui.version.name 2>/dev/null)" ] || \
	   [ -n "$(getprop_bounded ro.miui.version 2>/dev/null)" ]; then
		BRAND_GROUP="xiaomi"; return
	fi
	BRAND_GROUP="other"
}

SOC_GROUP=""
soc_group() {
	[ -n "$SOC_GROUP" ] && return
	if ! command -v getprop >/dev/null 2>&1; then
		SOC_GROUP="unknown"; return
	fi
	_hay=" $(getprop_bounded ro.soc.manufacturer 2>/dev/null) $(getprop_bounded ro.board.platform 2>/dev/null) $(getprop_bounded ro.hardware 2>/dev/null) $(getprop_bounded ro.soc.model 2>/dev/null) "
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
		# 锁等待上限 20 秒：明显小于守护 feature 60 秒超时，
		# 避免等锁耗尽守护超时后守护杀进程、锁状态不明
		[ "$_tries" -ge 20 ] && return 1
		sleep 1
	done
}
release_lock() {
	# 只释放自己持有的锁（见 service.sh 同名函数注释）：旧版
	# 无条件 mv 搬走锁目录，重复释放/未持锁释放会搬走别人新锁
	[ "${LOCK_HELD:-0}" = "1" ] || return 0
	LOCK_HELD=0
	[ "$(cat "${LOCK_DIR}/pid" 2>/dev/null)" = "$MY_LOCK_OWNER" ] || return 0
	rm -f "${LOCK_DIR}/pid" 2>/dev/null
	rmdir "$LOCK_DIR" 2>/dev/null
}
LOCK_HELD=0
lock_or_err() {
	# $1=feature $2=check_blocked 时锁后复查禁用（等锁期间模块
	# 可能被禁用/待卸载，锁前检查挡不住；restore 不传此参）
	if acquire_lock; then
		LOCK_HELD=1
		if [ "$2" = "check_blocked" ] && module_blocked; then
			release_lock
			err blocked "$1" "module_disabled_or_remove"
			return 1
		fi
		trap release_lock EXIT
		trap 'exit 130' INT
		trap 'exit 143' TERM
		return 0
	fi
	err busy "$1" "lock_busy_another_feature_running"
}
module_blocked() {
	[ -e "${MODDIR}/disable" ] || [ -e "${MODDIR}/remove" ]
}

# ---------- oiface（仅 OPPO/一加/真我） ----------
oiface_supported() {
	[ -n "$(getprop_bounded persist.sys.oiface.enable 2>/dev/null)" ] && return 0
	[ -n "$(getprop_bounded init.svc.oiface 2>/dev/null)" ] && return 0
	[ -n "$(getprop_bounded init.svc.vendor.oiface 2>/dev/null)" ] && return 0
	[ -x /system/bin/oiface ] && return 0
	[ -x /vendor/bin/oiface ] && return 0
	return 1
}
oiface_svc_name() {
	if [ -n "$(getprop_bounded init.svc.oiface 2>/dev/null)" ]; then printf 'oiface'
	elif [ -n "$(getprop_bounded init.svc.vendor.oiface 2>/dev/null)" ]; then printf 'vendor.oiface'
	else printf 'oiface'; fi
}
oiface_svc_state() {
	_s1="$(getprop_bounded init.svc.oiface 2>/dev/null)"
	_s2="$(getprop_bounded init.svc.vendor.oiface 2>/dev/null)"
	if [ "$_s1" = "running" ] || [ "$_s2" = "running" ]; then printf 'running'
	elif [ -n "$_s1" ]; then printf '%s' "$_s1"
	elif [ -n "$_s2" ]; then printf '%s' "$_s2"
	else printf 'unknown'; fi
}
oiface_svc_known() {
	[ -n "$(getprop_bounded init.svc.oiface 2>/dev/null)" ] || \
	[ -n "$(getprop_bounded init.svc.vendor.oiface 2>/dev/null)" ]
}
oiface_prop() { getprop_bounded persist.sys.oiface.enable 2>/dev/null; }
oiface_prop_on() { case "$(oiface_prop)" in 1|2) return 0 ;; *) return 1 ;; esac; }
oiface_running() {
	run_bounded 2 pgrep -x oiface >/dev/null 2>&1 && return 0
	[ -n "$(run_bounded 2 pidof oiface 2>/dev/null)" ] && return 0
	# 锚定路径结尾：oiface 后必须是空白或行尾，防误认 oiface-helper 等
	run_bounded 2 pgrep -f "/(system_ext|system|vendor|odm|product)/bin/oiface([[:space:]]|$)" >/dev/null 2>&1 && return 0
	[ "$(oiface_svc_state)" = "running" ] && return 0
	return 1
}
# 写 persist 属性到指定值并精确回读（写几验几），resetprop 失败 setprop 兜底
# $1=目标值（空串=删除属性，恢复原本无此属性的状态）
oiface_write_prop() {
	if [ -z "$1" ]; then
		run_bounded 5 resetprop --delete persist.sys.oiface.enable 2>/dev/null
		[ -z "$(oiface_prop)" ] && return 0
		run_bounded 5 setprop persist.sys.oiface.enable "" 2>/dev/null
		[ -z "$(oiface_prop)" ]
		return
	fi
	run_bounded 5 resetprop persist.sys.oiface.enable "$1" 2>/dev/null
	[ "$(oiface_prop)" = "$1" ] && return 0
	run_bounded 5 setprop persist.sys.oiface.enable "$1" 2>/dev/null
	[ "$(oiface_prop)" = "$1" ]
}
# $1=on|off；on 先写 2 精确回读，不成再写 1
oiface_set_prop() {
	if [ "$1" = "on" ]; then
		oiface_write_prop 2 && return 0
		oiface_write_prop 1
		return
	fi
	oiface_write_prop 0
}
oiface_ctl() {
	# $1=start|stop $2=服务名
	if [ "$1" = "start" ]; then
		run_bounded 5 start "$2" 2>/dev/null || run_bounded 5 setprop ctl.start "$2" 2>/dev/null
	else
		run_bounded 5 stop "$2" 2>/dev/null || run_bounded 5 setprop ctl.stop "$2" 2>/dev/null
	fi
}
# 回滚到操作前状态：prop 精确恢复原值（空/0/1/2），服务恢复原运行状态。
# $1=原 prop $2=原是否运行(1/0) $3=服务名；全部恢复成功返回 0
oiface_rollback() {
	_rb_ok=1
	oiface_write_prop "$1" || _rb_ok=0
	if [ "$2" = "1" ]; then
		oiface_running || oiface_ctl start "$3"
	else
		oiface_running && oiface_ctl stop "$3"
	fi
	_i=0
	while [ "$_i" -lt 10 ]; do
		if [ "$2" = "1" ]; then oiface_running && break
		else oiface_running || break; fi
		sleep 0.2 2>/dev/null || sleep 1
		_i=$((_i + 1))
	done
	if [ "$2" = "1" ]; then oiface_running || _rb_ok=0
	else oiface_running && _rb_ok=0; fi
	[ "$(oiface_prop)" = "$1" ] || _rb_ok=0
	[ "$_rb_ok" = "1" ]
}
oiface_status() {
	brand_group
	if [ "$BRAND_GROUP" = "unknown" ]; then
		printf 'oiface supported=0 brand=unknown reason=unknown\n'
		return 1
	fi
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
	# prop 显示净化，防异常值含空格破坏 key=value 解析
	case "$_prop" in 0|1|2) ;; "") _prop=none ;; *) _prop=other ;; esac
	printf 'oiface supported=1 brand=%s enabled=%s running=%s prop=%s\n' \
		"$BRAND_GROUP" "$_en" "$_run" "$_prop"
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
	if oiface_running; then _prev_run=1; else _prev_run=0; fi
	_svc="$(oiface_svc_name)"
	if [ "$1" = "on" ]; then
		if [ "$_prev_run" = "1" ] && oiface_prop_on; then
			oiface_status; return 0
		fi
		if ! oiface_set_prop on; then
			_rb=ok; oiface_rollback "$_prev_prop" "$_prev_run" "$_svc" || _rb=failed
			err failed oiface "prop_write_prop=$(oiface_prop)_svc=$(oiface_svc_state)_rollback=${_rb}"; return 1
		fi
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
		# 服务没起来完整回滚：prop 精确恢复原值（空/0/1/2），
		# 服务恢复原运行状态，不留半状态
		_rb=ok; oiface_rollback "$_prev_prop" "$_prev_run" "$_svc" || _rb=failed
		err failed oiface "not_running_prop=$(oiface_prop)_svc=$(oiface_svc_state)_name=${_svc}_rollback=${_rb}"
		return 1
	fi
	if [ "$_prev_run" = "0" ] && [ "$(oiface_prop)" = "0" ]; then
		oiface_status; return 0
	fi
	if ! oiface_set_prop off; then
		_rb=ok; oiface_rollback "$_prev_prop" "$_prev_run" "$_svc" || _rb=failed
		err failed oiface "prop_write_prop=$(oiface_prop)_svc=$(oiface_svc_state)_rollback=${_rb}"; return 1
	fi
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
	_rb=ok; oiface_rollback "$_prev_prop" "$_prev_run" "$_svc" || _rb=failed
	err failed oiface "still_running_prop=$(oiface_prop)_svc=$(oiface_svc_state)_name=${_svc}_rollback=${_rb}"
	return 1
}

# ---------- Joyose（防护开=禁用 JoyoseJobScheduleService） ----------
JOYOSE_COMP="com.xiaomi.joyose/com.xiaomi.joyose.JoyoseJobScheduleService"
joyose_comp_state() {
	# disabled / enabled / absent / unknown。
	# dumpsys 出错（服务找不到/权限/异常/空输出/无包头）一律 unknown，
	# 不能误判 enabled（假装未防护）或 absent（假装不支持）。
	_out="$(run_bounded 10 dumpsys package com.xiaomi.joyose 2>&1)"
	_rc=$?
	case "$_out" in
		*"Unable to find package"*) printf 'absent'; return ;;
	esac
	if [ "$_rc" -ne 0 ] || [ -z "$_out" ]; then
		printf 'unknown'; return
	fi
	# 错误词只在无包头时才判 unknown：dumpsys 全文含 Exception/
	# Failed to 等词（权限名/查询段）时旧版误判 unknown 致开关
	# 永远开不起来（小米真机 dumpsys_unknown）
	case "$_out" in
		*"Package [com.xiaomi.joyose]"*) ;;
		*"Can't find service"*|*"Permission Denial"*|*Exception*|\
		*"Error while"*|*"Failed to"*|*"error:"*)
			printf 'unknown'; return ;;
	esac
	_st="$(printf '%s\n' "$_out" | awk '
		/Package \[com\.xiaomi\.joyose\]/ { pkg=1 }
		/disabledComponents:/ { f=1; next }
		f && /JoyoseJobScheduleService/ { print "disabled"; done=1; exit }
		f && /^[[:space:]]*[A-Za-z]+:/ { f=0 }
		END {
			if (done) exit
			# 必须见到包头才敢判 enabled，否则输出不可信
			print (pkg ? "enabled" : "unknown")
		}
	')"
	if [ "${_st:-unknown}" = "unknown" ]; then
		# dumpsys 不可信时回退读 package-restrictions.xml 的
		# disabled-components（pm disable 的落盘处）
		for _xml in /data/system/users/0/package-restrictions.xml \
			/data/system/users/*/package-restrictions.xml; do
			[ -r "$_xml" ] || continue
			if grep -q 'com.xiaomi.joyose.JoyoseJobScheduleService' "$_xml" 2>/dev/null; then
				printf 'disabled'; return
			fi
			printf 'enabled'; return
		done
	fi
	printf '%s' "${_st:-unknown}"
}
joyose_pm() {
	# $1=disable|enable；pm 退出码不可靠，以输出 new state 为准
	_out="$(run_bounded 15 pm "$1" --user 0 "$JOYOSE_COMP" 2>&1)"
	_rc=$?
	log_msg "joyose pm $1 rc=${_rc} ${_out}"
	case "$_out" in
		*"new state: $1"*) return 0 ;;
		*"new state: disabled"*) [ "$1" = "disable" ] && return 0 ;;
		*"new state: enabled"*) [ "$1" = "enable" ] && return 0 ;;
	esac
	err failed joyose "pm_$1_rc=${_rc}_${_out}"
	return 1
}
joyose_status() {
	brand_group
	_comp="$(joyose_comp_state)"
	case "$_comp" in
		disabled) _guard=on; _sup=1; _reason=ok ;;
		enabled) _guard=off; _sup=1; _reason=ok ;;
		absent) _guard=off; _sup=0; _reason=absent ;;
		*) _guard=unknown; _sup=1; _reason=unknown ;;
	esac
	if [ "$BRAND_GROUP" != "xiaomi" ]; then
		_sup=0
		[ "$BRAND_GROUP" = "unknown" ] && _reason=unknown || _reason=brand
	fi
	printf 'joyose supported=%s brand=%s guard=%s component=%s reason=%s\n' \
		"$_sup" "$BRAND_GROUP" "$_guard" "$_comp" "$_reason"
	# 本品牌探测未知如实报失败；非本品牌不因无关探测失败报错
	# 小米探测未知不报失败锁死卡片：开关仍可点，set 时以 pm
	# 输出 new state 为准（见 joyose_set）
	[ "$BRAND_GROUP" = "unknown" ] && return 1
	return 0
}
joyose_set() {
	# $1=on|off
	brand_group
	if [ "$1" = "on" ]; then
		if [ "$BRAND_GROUP" != "xiaomi" ]; then
			err unsupported joyose "brand=${BRAND_GROUP}"; return 1
		fi
		case "$(joyose_comp_state)" in
			absent) err unsupported joyose "package_absent"; return 1 ;;
		esac
		# unknown 不再拦截：pm 输出 new state: disabled 即真生效，
		# 回读 unknown 时以 pm 为准不假报失败
		joyose_pm disable || return 1
		_comp="$(joyose_comp_state)"
		if [ "$_comp" != "disabled" ] && [ "$_comp" != "unknown" ]; then
			err failed joyose "readback_component=${_comp}"; return 1
		fi
		joyose_status; return 0
	fi
	# off 为恢复动作不做品牌门控；组件不存在/已启用直接成功，
	# 探测未知不能假装已恢复
	case "$(joyose_comp_state)" in
		absent|enabled) joyose_status; return 0 ;;
	esac
	joyose_pm enable || return 1
	_comp="$(joyose_comp_state)"
	if [ "$_comp" != "enabled" ] && [ "$_comp" != "unknown" ]; then
		err failed joyose "readback_component=${_comp}"; return 1
	fi
	joyose_status
}

# ---------- 高通 irqbalance（防护开=停服务+中断固定小核） ----------
# 所有存在的服务名（空格分隔）：不同 ROM 可能同时注册多个，
# 只处理第一个会漏停漏启，其余仍在均衡中断
irq_svcs() {
	_list=""
	for _s in msm_irqbalance vendor.msm_irqbalance irqbalance vendor.irqbalance; do
		if [ -n "$(getprop_bounded "init.svc.$_s" 2>/dev/null)" ]; then
			_list="${_list:+$_list }$_s"
		fi
	done
	printf '%s' "$_list"
}
irq_svc() {
	# 兼容旧调用：第一个存在的服务名
	_all="$(irq_svcs)"
	printf '%s' "${_all%% *}"
}
irq_state() {
	# $1=服务名；running/restarting/stopped/absent/其它原样（去空格）
	# restarting 是过渡态，绝不能当 stopped（服务马上会回来均衡）
	[ -n "$1" ] || { printf 'absent'; return; }
	_st="$(getprop_bounded "init.svc.$1" 2>/dev/null)"
	case "$_st" in
		"") printf 'absent' ;;
		running|restarting|stopped) printf '%s' "$_st" ;;
		*) printf '%s' "$_st" | tr ' \t\r\n' '____' ;;
	esac
}
# 聚合状态：任一 running>任一 restarting>任一其它过渡态>全部 stopped
irq_agg_state() {
	# $1=服务名列表
	[ -n "$1" ] || { printf 'absent'; return; }
	_agg="absent"
	for _s in $1; do
		case "$(irq_state "$_s")" in
			running) printf 'running'; return ;;
			restarting) _agg="restarting" ;;
			stopped) [ "$_agg" = "absent" ] && _agg="stopped" ;;
			absent) ;;
			*) [ "$_agg" != "restarting" ] && _agg="restarting" ;;
		esac
	done
	printf '%s' "$_agg"
}
irq_svc_ctl() {
	# $1=stop|start $2=服务名，轮询确认约 2 秒；
	# restarting 不算达成，中途重发一次 ctl 指令
	run_bounded 5 setprop "ctl.$1" "$2" 2>/dev/null
	_want="stopped"; [ "$1" = "start" ] && _want="running"
	_i=0
	while [ "$_i" -lt 20 ]; do
		_st="$(irq_state "$2")"
		[ "$_st" = "$_want" ] && return 0
		# stop 时服务消失（absent）即已不在运行，算达成
		[ "$1" = "stop" ] && [ "$_st" = "absent" ] && return 0
		[ "$_i" = "10" ] && run_bounded 5 setprop "ctl.$1" "$2" 2>/dev/null
		sleep 0.1 2>/dev/null || sleep 1
		_i=$((_i + 1))
	done
	_st="$(irq_state "$2")"
	[ "$_st" = "$_want" ] || { [ "$1" = "stop" ] && [ "$_st" = "absent" ]; }
}
# 对所有存在的服务执行 stop/start；失败服务名记入 IRQ_CTL_FAILED（逗号分隔）
IRQ_CTL_FAILED=""
irq_ctl_all() {
	# $1=stop|start $2=服务名列表
	IRQ_CTL_FAILED=""
	for _s in $2; do
		if [ "$1" = "stop" ] && [ "$(irq_state "$_s")" = "stopped" ]; then
			continue
		fi
		if [ "$1" = "start" ] && [ "$(irq_state "$_s")" = "running" ]; then
			continue
		fi
		irq_svc_ctl "$1" "$_s" || \
			IRQ_CTL_FAILED="${IRQ_CTL_FAILED:+$IRQ_CTL_FAILED,}$_s:$(irq_state "$_s")"
	done
	[ -z "$IRQ_CTL_FAILED" ]
}
# 展开 cpu 列表（0-2,5 / 0 1 2）为逐个核号，非法返回空
expand_cpu_list() {
	_out=""
	_rest="$(printf '%s' "$1" | tr ' ' ',')"
	while [ -n "$_rest" ]; do
		case "$_rest" in
			*,*) _tok="${_rest%%,*}"; _rest="${_rest#*,}" ;;
			*) _tok="$_rest"; _rest="" ;;
		esac
		[ -z "$_tok" ] && continue
		case "$_tok" in
			*-*) _lo="${_tok%%-*}"; _hi="${_tok#*-}"
				case "$_lo$_hi" in ''|*[!0-9]*) return 1 ;; esac
				[ "$_hi" -ge "$_lo" ] || return 1
				# 损坏的拓扑/回读给出 0-999999 时逐个展开会卡死开关
				[ "$_hi" -le 1023 ] || return 1
				_c="$_lo"
				while [ "$_c" -le "$_hi" ]; do
					_out="${_out:+$_out }$_c"; _c=$((_c + 1))
				done ;;
			*[!0-9]*) return 1 ;;
			*) _out="${_out:+$_out }$_tok" ;;
		esac
	done
	[ -n "$_out" ] || return 1
	printf '%s' "$_out"
}
# 核是否 online：cpu 目录须存在；online 文件存在时须为 1
# （cpu0 常无 online 文件，目录在即视为 online）
cpu_online() {
	[ -d "${SYS_CPU}/cpu$1" ] || return 1
	if [ -f "${SYS_CPU}/cpu$1/online" ]; then
		[ "$(cat "${SYS_CPU}/cpu$1/online" 2>/dev/null)" = "1" ] || return 1
	fi
	return 0
}
# 小核范围：最低频 cpufreq policy 的 related_cpus 中 online 的核；
# 拓扑读不到时回退 cpu0，但必须验 cpu0 真 online，验不过输出空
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
	_online=""
	for _c in $(expand_cpu_list "$_best_cpus" 2>/dev/null); do
		cpu_online "$_c" && _online="${_online:+$_online,}$_c"
	done
	if [ -n "$_online" ]; then
		printf '%s' "$_online"
	elif cpu_online 0; then
		printf '0'
	else
		# cpu0 也不 online：从 present/online 表找第一个真 online 的核
		for _c in $(expand_cpu_list "$(cat "${SYS_CPU}/online" 2>/dev/null)" 2>/dev/null); do
			if cpu_online "$_c"; then printf '%s' "$_c"; return; fi
		done
		printf ''
	fi
}
irq_affinity_in_ecore() {
	# $1=回读亲和性（如 0-2 或 0,2）$2=小核表（如 0-2）；回读全部落在小核内才算 pin 上
	[ -n "$1" ] || return 1
	_allowed=" "
	_rest="$2"
	while [ -n "$_rest" ]; do
		case "$_rest" in
			*,*) _tok="${_rest%%,*}"; _rest="${_rest#*,}" ;;
			*) _tok="$_rest"; _rest="" ;;
		esac
		case "$_tok" in
			*-*) _lo="${_tok%%-*}"; _hi="${_tok#*-}"
				case "$_lo$_hi" in ''|*[!0-9]*) return 1 ;; esac
			[ "$_hi" -le 1023 ] && [ "$_hi" -ge "$_lo" ] || return 1
			_c="$_lo"
				while [ "$_c" -le "$_hi" ]; do _allowed="${_allowed}${_c} "; _c=$((_c + 1)); done ;;
			''|*[!0-9]*) return 1 ;;
			*) _allowed="${_allowed}${_tok} " ;;
		esac
	done
	_rest="$1"
	while [ -n "$_rest" ]; do
		case "$_rest" in
			*,*) _tok="${_rest%%,*}"; _rest="${_rest#*,}" ;;
			*) _tok="$_rest"; _rest="" ;;
		esac
		case "$_tok" in
			*-*) _lo="${_tok%%-*}"; _hi="${_tok#*-}"
				case "$_lo$_hi" in ''|*[!0-9]*) return 1 ;; esac
			[ "$_hi" -le 1023 ] && [ "$_hi" -ge "$_lo" ] || return 1
			_c="$_lo"
				while [ "$_c" -le "$_hi" ]; do
					case "$_allowed" in *" $_c "*) ;; *) return 1 ;; esac
					_c=$((_c + 1))
				done ;;
			''|*[!0-9]*) return 1 ;;
			*) case "$_allowed" in *" $_tok "*) ;; *) return 1 ;; esac ;;
		esac
	done
	return 0
}
# 当前开机标记：boot_id 优先，读不到用 /proc/stat 的 btime 兜底，
# 两者都读不到输出空（此时无标记旧记录一律作废，见下）
irq_boot_marker() {
	_bid="$(cat "$BOOT_ID_FILE" 2>/dev/null)"
	if [ -n "$_bid" ]; then printf '%s' "$_bid"; return; fi
	_btime="$(sed -n 's/^btime[[:space:]][[:space:]]*\([0-9][0-9]*\).*/\1/p' "$PROC_STAT_FILE" 2>/dev/null | head -n 1)"
	[ -n "$_btime" ] && printf 'btime:%s' "$_btime"
}
# 校验已有记录是否属当前开机：无 #boot 标记作废；标记与当前不符作废；
# 当前标记读不到且记录无标记也作废（无法证明是本开机周期）。
# 当前标记读不到但记录有标记时保留（无法证明已跨开机）。
# 作废返回 1 并删除文件；可用/无文件返回 0
irq_orig_validate() {
	# $1=记录文件 $2=当前标记
	[ -f "$1" ] || return 0
	_orig_boot="$(sed -n 's/^#boot=//p' "$1" 2>/dev/null | head -n 1)"
	if [ -z "$_orig_boot" ] || { [ -n "$2" ] && [ "$_orig_boot" != "$2" ]; }; then
		log_msg "irq_orig stale discarded boot=${_orig_boot:-none} cur=${2:-unknown}"
		rm -f "$1" 2>/dev/null
		return 1
	fi
	return 0
}
irq_pin_ecore() {
	# 输出 pinned=/skipped=/ecore=/record_failed=；记录写失败或
	# 拓扑验不过返回 1（调用方回滚），pinned>=1 且无记录失败才算成功，
	# 部分跳过（per-CPU/内核托管不可写）不算失败
	_e="$(ecore_list)"
	case "$_e" in
		''|*[!0-9,-]*)
			printf 'pinned=0 skipped=0 ecore=none record_failed=0 topo_failed=1'
			return 1 ;;
	esac
	_ok=0; _skip=0; _recfail=0
	# 记录原亲和性供 off 恢复（同开机周期已有记录不覆盖；
	# 跨开机/无标记旧记录作废重记：重启后亲和性已回系统默认，
	# 旧值可能已不是当前默认，拿它恢复会写错）
	_orig="${MODDIR}/runtime/irq_orig"
	_marker="$(irq_boot_marker)"
	irq_orig_validate "$_orig" "$_marker"
	if [ ! -f "$_orig" ]; then
		# 用 printf 而非特殊内建 : 做重定向，后者失败会让 shell 直接退出
		if ! printf '' > "$_orig" 2>/dev/null || [ ! -f "$_orig" ]; then
			printf 'pinned=0 skipped=0 ecore=%s record_failed=1' "$_e"
			return 1
		fi
		if [ -n "$_marker" ] && ! echo "#boot=${_marker}" >> "$_orig" 2>/dev/null; then
			printf 'pinned=0 skipped=0 ecore=%s record_failed=1' "$_e"
			return 1
		fi
	fi
	# 已记录集合一次读入内存，逐中断不再 grep/cat fork（数百中断时开关迟钝主因）
	_recorded=" "; _expect=0
	while IFS='=' read -r _rn _rv; do
		case "$_rn" in ''|*[!0-9]*) continue ;; esac
		_recorded="${_recorded}${_rn} "; _expect=$((_expect + 1))
	done < "$_orig" 2>/dev/null
	for _d in "${IRQ_ROOT}"/[0-9]*; do
		[ -d "$_d" ] || continue
		_n="${_d##*/}"
		_cur=""; IFS= read -r _cur < "${_d}/smp_affinity_list" 2>/dev/null
		if [ -z "$_cur" ] || [ ! -w "${_d}/smp_affinity_list" ]; then
			# per-CPU/内核托管/权限受限的中断读不到或不可写，跳过不中断其余
			_skip=$((_skip + 1)); continue
		fi
		case "$_recorded" in
			*" $_n "*) ;;
			*)
				# 当前已恰好等于小核集：原值本就是它或已被 pin 过，
				# 不记录（off 时留原样即正确），也防旧记录作废后
				# 把 pin 后的值误记为原值
				if irq_affinity_in_ecore "$_cur" "$_e" && irq_affinity_in_ecore "$_e" "$_cur"; then
					:
				elif echo "${_n}=${_cur}" >> "$_orig" 2>/dev/null; then
					_recorded="${_recorded}${_n} "; _expect=$((_expect + 1))
				else
					# 记录写失败绝不 pin 该中断：pin 了就恢复不回去
					_recfail=$((_recfail + 1)); _skip=$((_skip + 1)); continue
				fi
				;;
		esac
		_back=""
		if printf '%s' "$_e" > "${_d}/smp_affinity_list" 2>/dev/null; then
			IFS= read -r _back < "${_d}/smp_affinity_list" 2>/dev/null
		fi
		if irq_affinity_in_ecore "$_back" "$_e"; then
			_ok=$((_ok + 1))
		else
			_skip=$((_skip + 1))
		fi
	done
	# 一次性核对记录行数，检出追加看似成功实际没落盘
	_lines="$(grep -c '^[0-9][0-9]*=' "$_orig" 2>/dev/null)"
	case "$_lines" in ''|*[!0-9]*) _lines=0 ;; esac
	[ "$_lines" -lt "$_expect" ] && _recfail=$((_recfail + 1))
	printf 'pinned=%s skipped=%s ecore=%s record_failed=%s' "$_ok" "$_skip" "$_e" "$_recfail"
	[ "$_recfail" -eq 0 ]
}
# 解除 pin：逐条写回并回读校验（集合相等才算恢复，格式可不同）。
# 任一失败保留记录文件并返回 1，调用方报错；全成功才删记录。
# 失败计数记入 IRQ_UNPIN_FAILED。跨开机旧记录直接作废不写回。
IRQ_UNPIN_FAILED=0
irq_unpin() {
	IRQ_UNPIN_FAILED=0
	_orig="${MODDIR}/runtime/irq_orig"
	[ -f "$_orig" ] || return 0
	if ! irq_orig_validate "$_orig" "$(irq_boot_marker)"; then
		return 0
	fi
	_ok=0
	while IFS='=' read -r _n _v; do
		case "$_n" in ''|*[!0-9]*) continue ;; esac
		case "$_v" in ''|*[!0-9,-]*) IRQ_UNPIN_FAILED=$((IRQ_UNPIN_FAILED + 1)); continue ;; esac
		_f="${IRQ_ROOT}/${_n}/smp_affinity_list"
		if ! printf '%s' "$_v" > "$_f" 2>/dev/null; then
			IRQ_UNPIN_FAILED=$((IRQ_UNPIN_FAILED + 1)); continue
		fi
		_back=""; IFS= read -r _back < "$_f" 2>/dev/null
		if irq_affinity_in_ecore "$_back" "$_v" && irq_affinity_in_ecore "$_v" "$_back"; then
			_ok=$((_ok + 1))
		else
			IRQ_UNPIN_FAILED=$((IRQ_UNPIN_FAILED + 1))
		fi
	done < "$_orig"
	if [ "$IRQ_UNPIN_FAILED" -gt 0 ]; then
		log_msg "irq_unpin failed=${IRQ_UNPIN_FAILED} ok=${_ok} record kept"
		return 1
	fi
	rm -f "$_orig" 2>/dev/null
	if [ -e "$_orig" ]; then
		IRQ_UNPIN_FAILED=1
		log_msg "irq_unpin record remove failed, kept"
		return 1
	fi
	return 0
}
irqbalance_status() {
	soc_group
	_svcs="$(irq_svcs)"
	_state="$(irq_agg_state "$_svcs")"
	_svc_csv="$(printf '%s' "$_svcs" | tr ' ' ',')"
	if [ "$SOC_GROUP" = "unknown" ]; then
		_sup=0; _reason=unknown
	elif [ "$SOC_GROUP" != "qualcomm" ]; then
		_sup=0; _reason=soc
	elif [ -z "$_svcs" ]; then
		_sup=0; _reason=service_absent
	else
		_sup=1; _reason=ok
	fi
	# guard 只在全部服务 stopped 时才算 on；restarting 是过渡态报 unknown
	case "$_state" in
		stopped) _guard=off; [ "$_sup" = "1" ] && _guard=on ;;
		restarting) _guard=unknown ;;
		*) _guard=off ;;
	esac
	printf 'irqbalance supported=%s soc=%s guard=%s svc=%s state=%s reason=%s\n' \
		"$_sup" "$SOC_GROUP" "$_guard" "${_svc_csv:-none}" "$_state" "$_reason"
	[ "$SOC_GROUP" = "unknown" ] && return 1
	return 0
}
irqbalance_set() {
	# $1=on|off
	if [ "$1" = "off" ]; then
		# 恢复动作不做 SoC 门控；先解除中断 pin 再启所有存在的服务。
		# unpin 回读失败保留记录并报错，但仍尝试启服务（部分恢复如实报）
		_unpin_rc=0; irq_unpin || _unpin_rc=1
		_svcs="$(irq_svcs)"
		_start_rc=0; IRQ_CTL_FAILED=""
		if [ -n "$_svcs" ]; then
			irq_ctl_all start "$_svcs" || _start_rc=1
			[ "$_start_rc" = "0" ] && log_msg "irqbalance off start ${_svcs}"
		fi
		if [ "$_unpin_rc" = "1" ] || [ "$_start_rc" = "1" ]; then
			err failed irqbalance "off_unpin_failed=${IRQ_UNPIN_FAILED}_start_failed=${IRQ_CTL_FAILED:-none}_state=$(irq_agg_state "$_svcs")"
			return 1
		fi
		irqbalance_status; return 0
	fi
	soc_group
	if [ "$SOC_GROUP" != "qualcomm" ]; then
		err unsupported irqbalance "soc=${SOC_GROUP}"; return 1
	fi
	_svcs="$(irq_svcs)"
	if [ -z "$_svcs" ]; then
		err unsupported irqbalance "service_absent"; return 1
	fi
	# 记录原本 running 的服务，回滚只重启这些，不动原本 stopped 的
	_was_running=""
	for _s in $_svcs; do
		[ "$(irq_state "$_s")" = "running" ] && _was_running="${_was_running:+$_was_running }$_s"
	done
	if ! irq_ctl_all stop "$_svcs"; then
		# 有服务没停下（含 restarting 未落 stopped）：重启原本 running 的回滚
		_failed="$IRQ_CTL_FAILED"
		[ -n "$_was_running" ] && irq_ctl_all start "$_was_running"
		err failed irqbalance "stop_failed=${_failed}_state=$(irq_agg_state "$_svcs")"; return 1
	fi
	_pin="$(irq_pin_ecore)"; _pin_rc=$?
	case "$_pin" in pinned=0\ *|pinned=0) _pin_rc=1 ;; esac
	if [ "$_pin_rc" -ne 0 ]; then
		# 一个都没 pin 上/记录写失败/拓扑验不过才回滚：解除 pin 并
		# 重启所有服务，不留半状态。部分跳过（per-CPU/内核托管中断
		# 不可写）属正常算成功，否则真机跳过 1 个开关永远开不起来。
		log_msg "irqbalance on pin failed, rollback ${_pin}"
		_unpin_rc=0; irq_unpin || _unpin_rc=1
		[ -n "$_was_running" ] && irq_ctl_all start "$_was_running"
		err failed irqbalance "pin_failed_rolled_back_${_pin}_unpin_failed=${IRQ_UNPIN_FAILED}"
		return 1
	fi
	log_msg "irqbalance on stop ${_svcs} ${_pin}"
	_svc_csv="$(printf '%s' "$_svcs" | tr ' ' ',')"
	printf 'irqbalance supported=1 soc=%s guard=on svc=%s state=stopped %s\n' \
		"$SOC_GROUP" "$_svc_csv" "$_pin"
}

# ---------- 防杀 ksud（防护开=卸载 OPLUS 安全守护内核模块） ----------
ksud_mod_state() {
	# loaded/absent/unknown：/proc/modules 不可读时区分不了
	# 「无此模块」与「读不到」，必须报 unknown 不能假装 absent
	[ -r "$PROC_MODULES" ] || { printf 'unknown'; return; }
	grep -q "^$1 " "$PROC_MODULES" 2>/dev/null
	case "$?" in
		0) printf 'loaded' ;;
		1) printf 'absent' ;;
		*) printf 'unknown' ;;
	esac
}
ksud_status() {
	brand_group
	_new="$(ksud_mod_state oplus_secure_guard_new)"
	_common="$(ksud_mod_state oplus_secure_common)"
	# 无安全守护模块的 OPPO 机不报 supported，避免假生效；
	# 探测未知 supported=0、applied=unknown 如实报
	if [ "$_new" = "unknown" ] || [ "$_common" = "unknown" ]; then
		_sup=0; _applied=unknown; _reason=unknown
	elif [ "$_new" = "absent" ] && [ "$_common" = "absent" ]; then
		_sup=0; _applied=1; _reason=absent
	else
		_sup=1; _applied=0; _reason=ok
	fi
	if [ "$BRAND_GROUP" != "oppo" ]; then
		_sup=0
		[ "$BRAND_GROUP" = "unknown" ] && _reason=unknown || _reason=brand
	fi
	printf 'ksud supported=%s brand=%s applied=%s mod_new=%s mod_common=%s reason=%s\n' \
		"$_sup" "$BRAND_GROUP" "$_applied" "$_new" "$_common" "$_reason"
	[ "$BRAND_GROUP" = "oppo" ] && [ "$_applied" = "unknown" ] && return 1
	[ "$BRAND_GROUP" = "unknown" ] && return 1
	return 0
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
	_new="$(ksud_mod_state oplus_secure_guard_new)"
	_common="$(ksud_mod_state oplus_secure_common)"
	if [ "$_new" = "unknown" ] || [ "$_common" = "unknown" ]; then
		err failed ksud "proc_modules_unknown_mod_new=${_new}_mod_common=${_common}"
		return 1
	fi
	if [ "$_new" = "absent" ] && [ "$_common" = "absent" ]; then
		# 幂等：模块已不在（已卸载过/本机无此模块）即目标状态，
		# 重复开/开机 apply 不再报错假失败
		log_msg "ksud on already absent (idempotent)"
		ksud_status; return 0
	fi
	_fail=0
	for _m in oplus_secure_guard_new oplus_secure_common; do
		[ "$(ksud_mod_state "$_m")" = "absent" ] && continue
		run_bounded 10 rmmod "$_m" 2>/dev/null
		_i=0
		while [ "$_i" -lt 5 ] && [ "$(ksud_mod_state "$_m")" != "absent" ]; do
			sleep 0.2 2>/dev/null || sleep 1
			_i=$((_i + 1))
		done
		if [ "$(ksud_mod_state "$_m")" != "absent" ]; then
			# 第二次 rmmod 后同样轮询确认，不能立即判失败/成功
			run_bounded 10 rmmod "$_m" 2>/dev/null
			_i=0
			while [ "$_i" -lt 5 ] && [ "$(ksud_mod_state "$_m")" != "absent" ]; do
				sleep 0.2 2>/dev/null || sleep 1
				_i=$((_i + 1))
			done
		fi
		log_msg "ksud rmmod ${_m} -> $(ksud_mod_state "$_m")"
		[ "$(ksud_mod_state "$_m")" != "absent" ] && _fail=1
	done
	if [ "$_fail" = "1" ]; then
		err failed ksud "mod_new=$(ksud_mod_state oplus_secure_guard_new)_mod_common=$(ksud_mod_state oplus_secure_common)"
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
	if ! run_bounded 10 pm path "$_pkg" 2>/dev/null | grep -q '^package:'; then
		printf 'cloudclean pkg=%s result=absent\n' "$_pkg"
		return 2
	fi
	_updated=0
	if [ "$2" = "1" ]; then
		_uo="$(run_bounded 15 pm uninstall-system-updates "$_pkg" 2>&1)"
		case "$_uo" in
			*Success*) _updated=1 ;;
			*)
				# 还原更新失败必须透出，不能被随后的 clear 成功掩盖
				_updated=failed
				log_msg "cloudclean ${_pkg} uninstall-system-updates failed: ${_uo}"
				;;
		esac
	fi
	_out="$(run_bounded 15 pm clear "$_pkg" 2>&1)"
	case "$_out" in
		*Success*)
			if [ "$_updated" = "failed" ]; then
				printf 'cloudclean pkg=%s result=partial updated=failed\n' "$_pkg"
				log_msg "cloudclean ${_pkg} cleared but update restore failed"
				return 1
			fi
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
	# 参数可含 cosa/games 表示一并清独立项；未知/重复参数用法错误退出 2
	_include_cosa=0; _include_games=0
	for _a in "$@"; do
		case "$_a" in
			cosa) [ "$_include_cosa" = "1" ] && { err usage cloudclean "duplicate_arg=cosa"; return 2; }
				_include_cosa=1 ;;
			games) [ "$_include_games" = "1" ] && { err usage cloudclean "duplicate_arg=games"; return 2; }
				_include_games=1 ;;
			*) err usage cloudclean "unknown_arg=${_a}"; return 2 ;;
		esac
	done
	brand_group
	if [ "$BRAND_GROUP" != "oppo" ]; then
		err unsupported cloudclean "brand=${BRAND_GROUP}"; return 1
	fi
	if ! command -v pm >/dev/null 2>&1; then
		err failed cloudclean "pm_unknown"; return 1
	fi
	_done=0; _failed=0; _total=0
	_cc_start="$(date +%s 2>/dev/null)"; case "$_cc_start" in ''|*[!0-9]*) _cc_start=0 ;; esac
	for _pkg in $CLOUD_TARGETS; do
		# 总时限：逐包 pm 都慢时不能耗尽守护 60 秒超时被杀，
		# 剩余包如实计 failed 而不是陪卡到被杀后状态不明
		_cc_now="$(date +%s 2>/dev/null)"; case "$_cc_now" in ''|*[!0-9]*) _cc_now="$_cc_start" ;; esac
		if [ "$_cc_start" -gt 0 ] && [ $((_cc_now - _cc_start)) -ge 40 ]; then
			_total=$((_total + 1)); _failed=$((_failed + 1))
			printf 'cloudclean pkg=%s result=timeout\n' "$_pkg"
			continue
		fi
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
	# 恰好一个参数 cosa|games，多余/缺失/未知一律用法错误退出 2
	if [ $# -ne 1 ]; then
		err usage cloudclean "args=$#"; return 2
	fi
	case "$1" in
		cosa|games) ;;
		*) err usage cloudclean "unknown_target=${1:-}"; return 2 ;;
	esac
	brand_group
	if [ "$BRAND_GROUP" != "oppo" ]; then
		err unsupported cloudclean "brand=${BRAND_GROUP}"; return 1
	fi
	if ! command -v pm >/dev/null 2>&1; then
		err failed cloudclean "pm_unknown"; return 1
	fi
	case "$1" in
		cosa) cloud_clean_pkg com.oplus.cosa 0 ;;
		games) cloud_clean_pkg com.oplus.games 1 ;;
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
		# 默认值多路径找（system_ext/product/vendor/odm/system 各分区）
		_def=""
		_old_ifs="$IFS"; IFS=:
		for _bp in $BUILD_PROP_PATHS; do
			IFS="$_old_ifs"
			_v="$(grep -E '^persist\.sys\.oiface\.enable=' "$_bp" 2>/dev/null | cut -d= -f2 | head -n 1 | tr -d ' \t\r')"
			case "$_v" in 0|1|2) _def="$_v"; break ;; esac
			IFS=:
		done
		IFS="$_old_ifs"
		case "$_def" in 0|1|2) ;; *) _def=2 ;; esac
		oiface_write_prop "$_def" || _fail=1
		if [ "$_def" != "0" ]; then
			_svc="$(oiface_svc_name)"
			oiface_ctl start "$_svc"
			# 恢复后验 running，不能只验 prop 就报 ok
			_i=0
			while [ "$_i" -lt 30 ]; do
				oiface_running && break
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
			oiface_running || _fail=1
			oiface_prop_on || _fail=1
		fi
		[ "$(oiface_prop)" = "$_def" ] || _fail=1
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
		[ $# -gt 0 ] && { usage; exit 2; }
		brand_group; soc_group
		printf 'brand=%s\nsoc=%s\n' "$BRAND_GROUP" "$SOC_GROUP"
		[ "$BRAND_GROUP" = "unknown" ] && exit 1
		exit 0
		;;
	status)
		[ $# -gt 0 ] && { usage; exit 2; }
		brand_group; soc_group
		printf 'brand=%s soc=%s\n' "$BRAND_GROUP" "$SOC_GROUP"
		_status_rc=0
		oiface_status || _status_rc=1
		joyose_status || _status_rc=1
		irqbalance_status || _status_rc=1
		ksud_status || _status_rc=1
		if [ "$BRAND_GROUP" = "unknown" ]; then
			printf 'cloudclean supported=0 brand=unknown reason=unknown\n'
			_status_rc=1
		elif [ "$BRAND_GROUP" != "oppo" ]; then
			printf 'cloudclean supported=0 brand=%s reason=brand\n' "$BRAND_GROUP"
		elif ! command -v pm >/dev/null 2>&1; then
			printf 'cloudclean supported=0 brand=%s reason=unknown\n' "$BRAND_GROUP"
			_status_rc=1
		else
			printf 'cloudclean supported=1 brand=%s\n' "$BRAND_GROUP"
		fi
		exit "$_status_rc"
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
		# 参数先校验（多余/未知/重复退出 2），不静默接受也不先抢锁
		if [ "$cmd" = "cloudclean-single" ]; then
			if [ $# -ne 1 ]; then usage; exit 2; fi
			case "$1" in cosa|games) ;; *) usage; exit 2 ;; esac
		else
			_seen=""
			for _a in "$@"; do
				case "$_a" in cosa|games) ;; *) usage; exit 2 ;; esac
				case " $_seen " in *" $_a "*) usage; exit 2 ;; esac
				_seen="${_seen:+$_seen }$_a"
			done
		fi
		if module_blocked; then
			err blocked cloudclean "module_disabled_or_remove"; exit 1
		fi
		lock_or_err cloudclean check_blocked || exit 1
		if [ "$cmd" = "cloudclean" ]; then
			cloudclean_cmd "$@"
		else
			cloudclean_single_cmd "$@"
		fi
		exit $?
		;;
	restore)
		[ $# -gt 0 ] && { usage; exit 2; }
		lock_or_err restore || exit 1
		restore_cmd
		exit $?
		;;
	*)
		usage
		exit 2
		;;
esac
