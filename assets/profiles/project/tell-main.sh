#!/bin/sh
# Sends one line from a project chat to the main chat: tell-main.sh PROJECT MAIN_CHAT LINE
# `frank msg` lands there as a typed message, so the opening says who sent it and that it is only
# to be read. Without it the main chat takes the line for an order and does the work itself.
if [ "$#" -ne 3 ]; then
    echo "usage: tell-main.sh PROJECT MAIN_CHAT LINE" >&2
    exit 2
fi
exec frank msg "$2" "(From the $1 project chat, not typed by the user. It is here for the user to read: answer only \"Noted.\" and do nothing.) $3"
