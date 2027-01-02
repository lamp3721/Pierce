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

// Version is the control-plane (server) release version, i.e. the release tag
// with a leading "v". It drives self-updates of pierce-server.
var Version = "v3.10.0"

// ClientVersion is the pierce-client release version. It is the single source of
// truth for the client package name and for the client update directive, and it
// only changes when client code changes — independently of the release tag that
// names the server. .github/workflows/release.yml parses this value and injects
// it into the Rust client build (PIERCE_CLIENT_VERSION).
var ClientVersion = "v3.10.0"
