// Package config loads runtime environment variables and constructs tuned HTTP clients.
package config

import (
	"cmp"
	"os"
	"strconv"
	"strings"
)

// S3Config holds credentials and endpoint configuration for an S3-compatible bucket.
type S3Config struct {
	AccessKeyID     string
	SecretAccessKey string
	Bucket          string
	Endpoint        string
	Region          string
}

// Configured reports whether the minimum S3 settings are present.
func (c S3Config) Configured() bool {
	return c.Bucket != "" && c.AccessKeyID != "" && c.SecretAccessKey != ""
}

// Config holds all runtime configuration loaded from environment variables.
type Config struct {
	Port                   string
	LogLevel               string
	RedisURL               string
	S3                     S3Config
	LogsS3                 S3Config
	OpenRouterAPIKey       string
	GoogleAPIKey           string
	GoogleGenAIAPIVersion  string
	BotToken               string
	FuzzyMatchURL          string
	CER                    string
	MemosURL               string
	MemosToken             string
	GitHubToken            string
	LOLAPIToken            string
	OpenCodeURL            string
	OpenCodeServerPassword string
	APIToken               string
	TelegramWebhookSecret  string
	MemosWebhookSecret     string
	RateLimitPerMin        int
	AliyunAccessKeyID      string
	AliyunAccessKeySecret  string
	AliyunSecurityToken    string
}

// Load reads configuration from environment variables with sensible defaults.
func Load() Config {
	return Config{
		Port:     cmp.Or(os.Getenv("PORT"), "3000"),
		LogLevel: cmp.Or(os.Getenv("LOG_LEVEL"), "info"),
		RedisURL: cmp.Or(os.Getenv("REDIS_URL"), os.Getenv("REDIS_PRIVATE_URL"), os.Getenv("VALKEY_URL"), "redis://localhost:6379"),
		S3: S3Config{
			AccessKeyID:     os.Getenv("S3_ACCESS_KEY_ID"),
			SecretAccessKey: os.Getenv("S3_SECRET_ACCESS_KEY"),
			Bucket:          os.Getenv("S3_BUCKET"),
			Endpoint:        os.Getenv("S3_ENDPOINT"),
			Region:          cmp.Or(os.Getenv("S3_REGION"), "auto"),
		},
		LogsS3: S3Config{
			AccessKeyID:     os.Getenv("LOGS_S3_ACCESS_KEY_ID"),
			SecretAccessKey: os.Getenv("LOGS_S3_SECRET_ACCESS_KEY"),
			Bucket:          os.Getenv("LOGS_S3_BUCKET"),
			Endpoint:        os.Getenv("LOGS_S3_ENDPOINT"),
			Region:          cmp.Or(os.Getenv("LOGS_S3_REGION"), "auto"),
		},
		OpenRouterAPIKey: os.Getenv("OPENROUTER_API_KEY"),
		GoogleAPIKey: cmp.Or(
			os.Getenv("GOOGLE_GENERATIVE_AI_API_KEY"),
			os.Getenv("GEMINI_API_KEY"),
			os.Getenv("GOOGLE_API_KEY"),
		),
		GoogleGenAIAPIVersion:  strings.TrimSpace(os.Getenv("GOOGLE_GENAI_API_VERSION")),
		BotToken:               strings.TrimSpace(os.Getenv("BOT_TOKEN")),
		FuzzyMatchURL:          os.Getenv("FUZZY_MATCH_URL"),
		CER:                    os.Getenv("CER"),
		MemosURL:               strings.TrimRight(os.Getenv("MEMOS_URL"), "/"),
		MemosToken:             os.Getenv("MEMOS_TOKEN"),
		GitHubToken:            os.Getenv("GITHUB_TOKEN"),
		LOLAPIToken:            os.Getenv("LOL_API_TOKEN"),
		OpenCodeURL:            strings.TrimRight(os.Getenv("OPENCODE_URL"), "/"),
		OpenCodeServerPassword: os.Getenv("OPENCODE_SERVER_PASSWORD"),
		APIToken:               cmp.Or(os.Getenv("API_TOKEN"), os.Getenv("RACHIBOT_API_TOKEN")),
		TelegramWebhookSecret:  os.Getenv("TELEGRAM_WEBHOOK_SECRET"),
		MemosWebhookSecret:     os.Getenv("MEMOS_WEBHOOK_SECRET"),
		RateLimitPerMin:        parsePositiveInt(os.Getenv("RATE_LIMIT_PER_MIN")),
		AliyunAccessKeyID: cmp.Or(
			strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_ACCESS_KEY_ID")),
			strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_ACCESS_KEY_Id")),
		),
		AliyunAccessKeySecret: strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_ACCESS_KEY_SECRET")),
		AliyunSecurityToken:   strings.TrimSpace(os.Getenv("ALIBABA_CLOUD_SECURITY_TOKEN")),
	}
}

func parsePositiveInt(raw string) int {
	n, err := strconv.Atoi(strings.TrimSpace(raw))
	if err != nil || n <= 0 {
		return 0
	}
	return n
}
