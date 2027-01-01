// Package version holds the pierced build version.
//
// Version is a plain var so release builds and container images can inject it
// at link time instead of shipping the default:
//
//	go build -ldflags "-X pierce/pierced/internal/version.Version=v1.4.1"
//
// .github/workflows/release.yml and Dockerfile.server inject the release tag
// that way; the value below is only the default used by local builds.
package version

// Version is the control-plane release version (leading "v" when released).
var Version = "v1.4.0"
