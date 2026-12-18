#!/usr/bin/env bash
set -e

log() {
	echo "[mumble] $*"
}

export PUID=${PUID:-10000}
export PGID=${PGID:-10000}
MUMBLE_CHOWN_DATA=${MUMBLE_CHOWN_DATA:-true}

readonly DATA_DIR="/data"
readonly BARE_BONES_CONFIG_FILE="/etc/mumble/bare_config.ini"
readonly CONFIG_REGEX="^(\;|\#)?\ *([a-zA-Z_0-9]+)=.*"
CONFIG_FILE="${DATA_DIR}/mumble_server_config.ini"

readonly SENSITIVE_CONFIGS=(
	"dbPassword"
	"icesecretread"
	"icesecretwrite"
	"serverpassword"
	"registerpassword"
	"sslPassPhrase"
)

readarray -t existing_config_options < <(sed -En "s/$CONFIG_REGEX/\2/p" "$BARE_BONES_CONFIG_FILE")

declare -a server_invocation=("${@}")
declare -a used_configs

server_version="$( "${server_invocation[@]}" --version | grep -o "[[:digit:]]\+\.[[:digit:]]\+\.[[:digit:]]\+" | head -n 1 )"
if [[ -z "$server_version" ]]; then
	>&2 log "Failed at obtaining/parsing server version"
	exit 1
fi
log "Using RustPTT Mumble server version ${server_version}"

version_components=( ${server_version//./ } )
if [[ ${version_components[0]} -gt 1 ]] || [[ ${version_components[1]} -gt 5 ]]; then
	use_legacy_cli_args=false
else
	use_legacy_cli_args=true
fi

normalize_cli_arg() {
	local arg="$1"
	if [[ "$use_legacy_cli_args" = "true" ]]; then
		case "$arg" in
			"--foreground") arg="-fg" ;;
			"--verbose") arg="-v" ;;
			"--ini") arg="-ini" ;;
			"--set-su-pw") arg="-supw" ;;
		esac
	fi
	echo "$arg"
}

server_invocation+=( "$( normalize_cli_arg "--foreground" )" )

normalize_name() {
	local uppercase="${1^^}"
	echo "${uppercase//_/}"
}

declare -A option_for
for config in "${existing_config_options[@]}"; do
	option_for["$(normalize_name "$config")"]="$config"
done

array_contains() {
	local array_expansion="$1[@]" seeking="$2"
	for element in "${!array_expansion}"; do
		[[ "$element" = "$seeking" ]] && return 0
	done
	return 1
}

set_config() {
	local config_name="$1" config_value="$2" is_default="$3"
	local apply_value=true

	[[ "$is_default" = true ]] && array_contains "used_configs" "$config_name" && apply_value=false
	[[ "$apply_value" != true ]] && return 0

	if array_contains "SENSITIVE_CONFIGS" "$config_name"; then
		log "Setting config \"$config_name\" to: *********"
	else
		log "Setting config \"$config_name\" to: '$config_value'"
	fi
	used_configs+=("$config_name")
	echo "${config_name}=${config_value}" >> "$CONFIG_FILE"
}

if [[ "$1" = "bash" || "$1" = "sh" ]]; then
	exec "${@}"
fi

if [[ -f "$MUMBLE_CUSTOM_CONFIG_FILE" ]]; then
	log "Using manually specified config file at $MUMBLE_CUSTOM_CONFIG_FILE"
	CONFIG_FILE="$MUMBLE_CUSTOM_CONFIG_FILE"
else
	echo -e "# Config file automatically generated from MUMBLE_CONFIG_* environment variables\n" > "${CONFIG_FILE}"

	while IFS='=' read -d '' -r var value; do
		config_option="${option_for[$(normalize_name "$var")]}"
		if [[ -z "$config_option" ]]; then
			if [[ "$MUMBLE_ACCEPT_UNKNOWN_SETTINGS" = true ]]; then
				set_config "$var" "$value"
			else
				>&2 log "[ERROR]: Unable to find config corresponding to variable \"$var\""
				exit 1
			fi
		else
			set_config "$config_option" "$value"
		fi
	done < <( printenv --null | sed -zn 's/^MUMBLE_CONFIG_//p' )

	OLD_DB_FILE="${DATA_DIR}/murmur.sqlite"
	if [[ -f "$OLD_DB_FILE" ]]; then
		set_config "database" "$OLD_DB_FILE" true
	else
		set_config "database" "${DATA_DIR}/mumble-server.sqlite" true
	fi
	set_config "timeout" 600 true
	set_config "port" 64738 true
	set_config "users" 100 true
fi

[[ "$MUMBLE_VERBOSE" = true ]] && server_invocation+=( "$( normalize_cli_arg "--verbose" )" )
server_invocation+=( "$( normalize_cli_arg "--ini" )" "${CONFIG_FILE}" )

if [[ -n "${MUMBLE_SUPERUSER_PASSWORD}" ]]; then
	"${server_invocation[@]}" "$( normalize_cli_arg "--set-su-pw" )" "$MUMBLE_SUPERUSER_PASSWORD"
	log "Successfully configured superuser password"
fi

if [[ "$(id -u)" = "0" ]] && [[ "${PUID}" != "0" ]] && [[ "${MUMBLE_CHOWN_DATA}" = true ]]; then
	chown -R ${PUID}:${PGID} /data
fi

log "Running RustPTT Mumble server as uid=${PUID} gid=${PGID}"
log "Starting: ${server_invocation[*]}"

if [[ "$(id -u)" = "0" ]] && [[ "${PUID}" != "0" ]]; then
	exec gosu ${PUID}:${PGID} "${server_invocation[@]}"
else
	exec "${server_invocation[@]}"
fi
