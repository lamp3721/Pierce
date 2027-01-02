package api_test

// Request builders for the two-primitive tunnel model (docs/model.md §2).

func domainBody(name, clientID string, domains []string, upstream, tlsUpstream string, paths []map[string]any) map[string]any {
	body := map[string]any{
		"kind":      "domain",
		"name":      name,
		"client_id": clientID,
		"domains":   domains,
		"upstream":  upstream,
		"enabled":   true,
	}
	if tlsUpstream != "" {
		body["tls_upstream"] = tlsUpstream
	}
	if len(paths) > 0 {
		body["paths"] = paths
	}
	return body
}

// siteBody is a compatibility helper for older tests: it builds a domain route
// where httpUpstream becomes the plaintext upstream and (only when
// backend=tls) httpsUpstream becomes the TLS passthrough upstream.
func siteBody(name, clientID string, domains []string, httpUpstream string, httpsUpstream, backend string) map[string]any {
	upstream := httpUpstream
	if upstream == "" {
		upstream = httpsUpstream
	}
	tlsUpstream := ""
	if httpsUpstream != "" && backend == "tls" {
		tlsUpstream = httpsUpstream
	}
	return domainBody(name, clientID, domains, upstream, tlsUpstream, nil)
}

func pathInput(prefix, upstream string) map[string]any {
	return map[string]any{"prefix": prefix, "upstream": upstream}
}

func portBody(name, clientID string, bindPort int, upstream string) map[string]any {
	return map[string]any{
		"kind":      "port",
		"name":      name,
		"client_id": clientID,
		"bind_port": bindPort,
		"upstream":  upstream,
		"enabled":   true,
	}
}
