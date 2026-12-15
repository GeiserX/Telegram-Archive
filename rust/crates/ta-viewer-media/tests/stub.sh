#!/bin/sh
printf '%s\0' "${0##*/}" "$@" >> "$TA_STUB_LOG"
