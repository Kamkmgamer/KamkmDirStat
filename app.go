package main

import (
	"encoding/json"
	"runtime"

	"github.com/Kamkmgamer/KamkmDirStat/internal/driveindex"
	"github.com/Kamkmgamer/KamkmDirStat/internal/drives"
	"github.com/Kamkmgamer/KamkmDirStat/internal/history"
)

// window is the part of a webview the app uses. WebView2 on Windows and the webview
// library on Linux and macOS both provide it.
type window interface {
	Bind(name string, f interface{}) error
	SetTitle(title string)
	SetHtml(html string)
	Run()
}

const (
	windowTitle  = "KamkmDirStat"
	windowWidth  = 1320
	windowHeight = 850
)

// Monitoring history is kept beside the settings.
func init() { history.Dir = func() (string, error) { return settingsDir() } }

// appPlatform tells the page which operating system it runs on: windows, linux or darwin.
func appPlatform() string { return runtime.GOOS }

// bindAll exposes the app's functions to the page. extra holds platform-only functions.
func bindAll(w window, extra map[string]interface{}) error {
	functions := map[string]interface{}{
		"appPlatform":         appPlatform,
		"startResolve":        startResolve,
		"resolveStatus":       resolveStatus,
		"startFingerprint":    startFingerprint,
		"fingerprintStatus":   fingerprintStatus,
		"trustHostKey":        trustHostKey,
		"startScan":           startScan,
		"scanStatus":          scanStatusFor,
		"cancelScan":          cancelScanFor,
		"clearResults":        clearResultsFor,
		"startView":           startViewFor,
		"viewStatus":          viewStatusFor,
		"startSearch":         startSearchFor,
		"searchStatus":        searchStatusFor,
		"startOpen":           startOpen,
		"openStatus":          openStatus,
		"cancelOpen":          cancelOpen,
		"driveIndexStatus":    driveindex.Current,
		"refreshDriveIndex":   driveindex.Refresh,
		"setupIndexService":   driveindex.SetupService,
		"startMonitor":        startMonitor,
		"stopMonitor":         stopMonitorFor,
		"monitorStatus":       monitorStatusFor,
		"monitorAction":       monitorActionFor,
		"monitorHistory":      history.Get,
		"clearMonitorHistory": history.Clear,
		"historyMachines":     history.Machines,
		"listDrives":          drives.List,
		"saveSettings":        saveSettings,
		"exportTheme":         exportTheme,
		"startCleanupFind":    startCleanupFind,
		"cleanupStatus":       cleanupStatus,
		"startCleanup":        startCleanup,
		"cancelCleanup":       cancelCleanup,
		"revealCleanupPath":   revealCleanupPath,
		"startDelete":         startDelete,
		"deleteStatus":        deleteStatus,
	}
	for name, f := range extra {
		functions[name] = f
	}
	for name, f := range functions {
		if err := w.Bind(name, f); err != nil {
			return err
		}
	}
	return nil
}

// runWindow shows the page with the saved settings until the window closes, then stops any
// running work.
func runWindow(w window, settings json.RawMessage, extra map[string]interface{}) error {
	defer driveindex.Stop()
	defer closeResults()
	defer stopAllMonitors()
	defer history.Close()
	defer cancelOpen()
	defer cancelCleanup()
	w.SetTitle(windowTitle)
	go resumeDetached()
	if err := bindAll(w, extra); err != nil {
		return err
	}
	w.SetHtml(pageWithSettings(page, settings))
	w.Run()
	return nil
}
