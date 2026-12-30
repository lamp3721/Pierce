package config

import (
	"fmt"
	"strconv"
	"strings"
)

// ParsePortRanges parses a port_range spec such as "10000-20000" or
// "10000-20000,2200". An empty spec means unrestricted.
func ParsePortRanges(spec string) ([][2]int, error) {
	spec = strings.TrimSpace(spec)
	if spec == "" {
		return nil, nil
	}
	parts := strings.Split(spec, ",")
	ranges := make([][2]int, 0, len(parts))
	for _, part := range parts {
		part = strings.TrimSpace(part)
		if part == "" {
			continue
		}
		var lo, hi int
		if strings.Contains(part, "-") {
			bounds := strings.SplitN(part, "-", 2)
			a, err := strconv.Atoi(strings.TrimSpace(bounds[0]))
			if err != nil {
				return nil, fmt.Errorf("invalid port range %q", part)
			}
			b, err := strconv.Atoi(strings.TrimSpace(bounds[1]))
			if err != nil {
				return nil, fmt.Errorf("invalid port range %q", part)
			}
			lo, hi = a, b
		} else {
			p, err := strconv.Atoi(part)
			if err != nil {
				return nil, fmt.Errorf("invalid port range %q", part)
			}
			lo, hi = p, p
		}
		if lo < 1 || lo > 65535 || hi < 1 || hi > 65535 {
			return nil, fmt.Errorf("port range %q out of 1-65535", part)
		}
		if lo > hi {
			return nil, fmt.Errorf("port range %q has low > high", part)
		}
		ranges = append(ranges, [2]int{lo, hi})
	}
	return ranges, nil
}

// PortRangeAllows reports whether port is permitted by spec. An empty spec
// allows every port; an unparsable spec allows nothing.
func PortRangeAllows(spec string, port int) bool {
	spec = strings.TrimSpace(spec)
	if spec == "" {
		return true
	}
	ranges, err := ParsePortRanges(spec)
	if err != nil {
		return false
	}
	for _, r := range ranges {
		if port >= r[0] && port <= r[1] {
			return true
		}
	}
	return false
}
