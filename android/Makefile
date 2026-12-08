.PHONY: build install clean

build:
	./gradlew assembleRelease

install:
	./gradlew assembleDebug
	adb install -r app/build/outputs/apk/debug/app-debug.apk

clean:
	./gradlew clean
