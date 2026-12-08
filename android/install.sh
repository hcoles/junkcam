#!/bin/bash
set -e
echo "Uninstalling old version..."
adb uninstall com.example.junkcam || true
echo "Building and installing..."
./gradlew assembleDebug
adb install app/build/outputs/apk/debug/app-debug.apk
