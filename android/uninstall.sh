#!/bin/bash
set -e
echo "Uninstalling old version..."
adb uninstall com.example.junkcam || true
