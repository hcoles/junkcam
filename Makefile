.PHONY: all build android linux clean install uninstall

all: build

build: android linux

android:
	$(MAKE) -C android build

linux:
	$(MAKE) -C linux build

install: install-linux install-android

install-android:
	$(MAKE) -C android install

install-linux:
	$(MAKE) -C linux install

uninstall: uninstall-android uninstall-linux

uninstall-android:
	$(MAKE) -C android uninstall

uninstall-linux:
	$(MAKE) -C linux uninstall

clean:
	$(MAKE) -C android clean
	$(MAKE) -C linux clean
