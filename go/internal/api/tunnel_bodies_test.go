package api_test

// v3 tunnel request builders shared by the API tests (docs/spec-v3.md §2).

func siteBody(name, clientID string, domains []string, httpUpstream string, httpsUpstream, backend string) map[string]any {
	var httpBlock, httpsBlock map[string]any
	if httpUpstream != "" {
		httpBlock = map[string]any{"upstream": httpUpstream}
	}
	if httpsUpstream != "" {
		httpsBlock = map[string]any{"upstream": httpsUpstream, "backend": backend}
	}
	return siteBodyFull(name, clientID, domains, httpBlock, httpsBlock)
}

func siteBodyFull(name, clientID string, domains []string, httpBlock, httpsBlock map[string]any) map[string]any {
	body := map[string]any{
		"kind":      "site",
		"name":      name,
		"client_id": clientID,
		"domains":   domains,
		"enabled":   true,
	}
	if httpBlock != nil {
		body["http"] = httpBlock
	}
	if httpsBlock != nil {
		body["https"] = httpsBlock
	}
	return body
}

func httpPathsBlock(upstream string, prefixes ...string) map[string]any {
	paths := make([]map[string]any, 0, len(prefixes))
	for _, p := range prefixes {
		paths = append(paths, map[string]any{"prefix": p, "upstream": upstream})
	}
	return map[string]any{"upstream": upstream, "paths": paths}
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
