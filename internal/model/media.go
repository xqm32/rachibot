package model

import (
	"encoding/base64"
	"errors"
	"fmt"
	"mime"
	"net/url"
	"strings"
)

// NormalizeMIME parses raw as a MIME media type, strips parameters (such as charset),
// lowercases it, and canonicalizes common image aliases (e.g., image/jpg -> image/jpeg).
func NormalizeMIME(raw string) string {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return ""
	}
	mediaType, _, err := mime.ParseMediaType(trimmed)
	if err != nil {
		mediaType = strings.ToLower(trimmed)
	} else {
		mediaType = strings.ToLower(mediaType)
	}
	switch mediaType {
	case "image/jpg", "image/pjpeg":
		return "image/jpeg"
	case "image/x-png":
		return "image/png"
	default:
		return mediaType
	}
}

// DecodeDataURL decodes an RFC 2397 data URL while enforcing an optional maxBytes
// decoded payload bound (when maxBytes > 0), returning the bytes and raw declared MIME type.
func DecodeDataURL(rawURL string, maxBytes int) ([]byte, string, error) {
	if len(rawURL) < 5 || !strings.EqualFold(rawURL[:5], "data:") {
		return nil, "", errors.New("invalid data url: missing data: prefix")
	}
	meta, payload, ok := strings.Cut(rawURL[len("data:"):], ",")
	if !ok {
		return nil, "", errors.New("invalid data url: missing comma")
	}

	var declaredMIME string
	isBase64 := false
	for i, seg := range strings.Split(meta, ";") {
		seg = strings.TrimSpace(seg)
		if i == 0 {
			declaredMIME = seg
			continue
		}
		if strings.EqualFold(seg, "base64") {
			isBase64 = true
		}
	}

	var data []byte
	if isBase64 {
		cleaned := payload
		if strings.ContainsAny(payload, "\r\n \t") {
			cleaned = strings.Map(func(r rune) rune {
				switch r {
				case '\r', '\n', ' ', '\t':
					return -1
				default:
					return r
				}
			}, payload)
		}
		if maxBytes > 0 && base64.StdEncoding.DecodedLen(len(cleaned)) > maxBytes+4 {
			return nil, "", fmt.Errorf("data url exceeds %d bytes", maxBytes)
		}
		var err error
		for _, enc := range []*base64.Encoding{
			base64.StdEncoding,
			base64.RawStdEncoding,
			base64.URLEncoding,
			base64.RawURLEncoding,
		} {
			if data, err = enc.DecodeString(cleaned); err == nil {
				break
			}
		}
		if err != nil {
			return nil, "", fmt.Errorf("decode data url base64: %w", err)
		}
	} else {
		unescaped, err := url.PathUnescape(payload)
		if err != nil {
			return nil, "", fmt.Errorf("decode data url payload: %w", err)
		}
		data = []byte(unescaped)
	}

	if maxBytes > 0 && len(data) > maxBytes {
		return nil, "", fmt.Errorf("data url exceeds %d bytes", maxBytes)
	}
	return data, declaredMIME, nil
}
