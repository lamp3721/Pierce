// Package version holds the pierced build version. It can be overridden at
// build time with: -ldflags "-X pierce/pierced/internal/version.Version=v1.4.0".
package version

// Version is the control-plane release version (with leading "v").
var Version = "v1.4.0"
