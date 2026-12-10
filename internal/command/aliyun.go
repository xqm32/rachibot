package command

import (
	"context"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"maps"
	"net/http"
	"net/url"
	"os"
	"slices"
	"strings"
	"time"

	"github.com/xqm32/rachibot/internal/model"
)

const aliyunEmptyPayloadSHA256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

var aliyunBSSEndpoint = "https://business.aliyuncs.com"

type aliyunCredentials struct {
	accessKeyID     string
	accessKeySecret string
	securityToken   string
}

type aliyunBalanceResponse struct {
	Code    string `json:"Code"`
	Message string `json:"Message"`
	Success *bool  `json:"Success"`
	Data    *struct {
		AvailableAmount string `json:"AvailableAmount"`
	} `json:"Data"`
}

func loadAliyunCredentials() (aliyunCredentials, error) {
	accessKeyID := strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_ACCESS_KEY_ID"))
	if accessKeyID == "" {
		accessKeyID = strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_ACCESS_KEY_Id"))
	}
	accessKeySecret := strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET"))
	if accessKeyID == "" || accessKeySecret == "" {
		return aliyunCredentials{}, model.ErrServiceUnavailable("alibaba cloud credentials are not configured")
	}
	return aliyunCredentials{
		accessKeyID:     accessKeyID,
		accessKeySecret: accessKeySecret,
		securityToken:   strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_SECURITY_TOKEN")),
	}, nil
}

// signAliyunACS3 computes the ACS3-HMAC-SHA256 Authorization header value for an empty-body POST / RPC request.
func signAliyunACS3(headers map[string]string, accessKeyID, accessKeySecret string) string {
	normalized := make(map[string]string, len(headers))
	signedKeys := make([]string, 0, len(headers))
	for k, v := range headers {
		lk := strings.ToLower(k)
		if lk == "host" || lk == "content-type" || strings.HasPrefix(lk, "x-acs-") {
			if _, seen := normalized[lk]; !seen {
				signedKeys = append(signedKeys, lk)
			}
			normalized[lk] = strings.TrimSpace(v)
		}
	}
	slices.Sort(signedKeys)

	var canonicalHeaders strings.Builder
	for _, k := range signedKeys {
		canonicalHeaders.WriteString(k)
		canonicalHeaders.WriteByte(':')
		canonicalHeaders.WriteString(normalized[k])
		canonicalHeaders.WriteByte('\n')
	}
	signedHeaders := strings.Join(signedKeys, ";")

	canonicalRequest := http.MethodPost + "\n/\n\n" +
		canonicalHeaders.String() + "\n" +
		signedHeaders + "\n" +
		aliyunEmptyPayloadSHA256

	hashedCanonical := sha256.Sum256([]byte(canonicalRequest))
	stringToSign := "ACS3-HMAC-SHA256\n" + hex.EncodeToString(hashedCanonical[:])

	mac := hmac.New(sha256.New, []byte(accessKeySecret))
	_, _ = mac.Write([]byte(stringToSign))
	signature := hex.EncodeToString(mac.Sum(nil))

	return fmt.Sprintf("ACS3-HMAC-SHA256 Credential=%s,SignedHeaders=%s,Signature=%s", accessKeyID, signedHeaders, signature)
}

func newAliyunNonce() string {
	var buf [16]byte
	_, _ = rand.Read(buf[:])
	return hex.EncodeToString(buf[:])
}

func queryAliyunBalance(ctx context.Context, client *http.Client, now time.Time) (string, error) {
	creds, err := loadAliyunCredentials()
	if err != nil {
		return "", err
	}

	u, err := url.Parse(aliyunBSSEndpoint)
	if err != nil || u.Host == "" {
		return "", fmt.Errorf("invalid aliyun endpoint %q", aliyunBSSEndpoint)
	}
	targetURL := strings.TrimRight(aliyunBSSEndpoint, "/") + "/"

	headers := map[string]string{
		"accept":                "application/json",
		"x-acs-action":          "QueryAccountBalance",
		"x-acs-version":         "2017-12-14",
		"x-acs-date":            now.UTC().Format("2006-01-02T15:04:05Z"),
		"x-acs-signature-nonce": newAliyunNonce(),
		"x-acs-content-sha256":  aliyunEmptyPayloadSHA256,
	}
	if creds.securityToken != "" {
		headers["x-acs-accesskey-id"] = creds.accessKeyID
		headers["x-acs-security-token"] = creds.securityToken
	}

	signHeaders := make(map[string]string, len(headers)+1)
	maps.Copy(signHeaders, headers)
	signHeaders["host"] = u.Host

	headers["Authorization"] = signAliyunACS3(
		signHeaders,
		creds.accessKeyID,
		creds.accessKeySecret,
	)

	resp, err := fetchJSON[aliyunBalanceResponse](ctx, client, http.MethodPost, targetURL, nil, headers, maxShortRespBytes)
	if err != nil {
		return "", err
	}
	if resp.Success != nil && !*resp.Success {
		msg := strings.TrimSpace(resp.Message)
		if msg == "" {
			msg = strings.TrimSpace(resp.Code)
		}
		if msg == "" {
			msg = "query account balance failed"
		}
		return "", model.ErrServiceUnavailable(msg)
	}
	if resp.Data == nil || resp.Data.AvailableAmount == "" {
		return "", model.ErrServiceUnavailable("empty balance response")
	}
	return resp.Data.AvailableAmount, nil
}
