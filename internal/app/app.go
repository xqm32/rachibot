// Package app wires shared runtime dependencies, providers, and lifecycle helpers
// for the server and bot entrypoints.
package app

import (
	"context"
	"log/slog"
	"net/http"
	"sync"
	"time"

	"github.com/xqm32/rachibot/internal/cards"
	"github.com/xqm32/rachibot/internal/command"
	"github.com/xqm32/rachibot/internal/config"
	"github.com/xqm32/rachibot/internal/memos"
	"github.com/xqm32/rachibot/internal/pipeline"
	"github.com/xqm32/rachibot/internal/provider/gemini"
	"github.com/xqm32/rachibot/internal/provider/opencode"
	"github.com/xqm32/rachibot/internal/provider/openrouter"
	"github.com/xqm32/rachibot/internal/server"
	"github.com/xqm32/rachibot/internal/store"
	"github.com/xqm32/rachibot/internal/telegram"
	"github.com/xqm32/rachibot/internal/telemetry"
)

// App holds the initialized runtime components shared by server and bot commands.
type App struct {
	Cfg          config.Config
	KV           *store.RedisStore
	HTTPClient   *http.Client
	httpClients  []*http.Client
	Memos        *memos.Client
	Pipeline     *pipeline.Pipeline
	Bot          *telegram.Bot
	Server       *server.Server
	cancelBG     context.CancelFunc
	shutdownOTel func(context.Context) error
}

// New loads configuration and constructs all stores, HTTP clients, AI providers, and handlers.
func New(ctx context.Context, serviceName string) (*App, error) {
	cfg := config.Load()

	shutdownOTel, err := telemetry.SetupOTel(ctx, serviceName)
	if err != nil {
		slog.WarnContext(ctx, "opentelemetry initialization failed; tracing disabled", "err", err)
		shutdownOTel = nil
	}

	kv, err := store.NewRedisStore(cfg.RedisURL)
	if err != nil {
		if shutdownOTel != nil {
			shutCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			_ = shutdownOTel(shutCtx)
			cancel()
		}
		return nil, err
	}

	sharedTransport := telemetry.WrapTransport(config.NewBaseTransport())

	aiHTTPClient := config.NewHTTPClientWithTransport(10*time.Minute, sharedTransport)
	apiHTTPClient := config.NewHTTPClientWithTransport(30*time.Second, sharedTransport)
	tgHTTPClient := config.NewHTTPClientWithTransport(60*time.Second, sharedTransport)

	mainS3 := store.NewS3StoreWithHTTPClient(cfg.S3, apiHTTPClient)
	logsS3 := store.NewS3StoreWithHTTPClient(cfg.LogsS3, apiHTTPClient)

	publicHTTPClient := config.NewSafePublicHTTPClient(20 * time.Second)
	publicHTTPClient.Transport = telemetry.WrapTransport(publicHTTPClient.Transport)

	memosClient := memos.NewClient(cfg.MemosURL, cfg.MemosToken, apiHTTPClient)
	orProvider := openrouter.NewProvider(cfg.OpenRouterAPIKey, aiHTTPClient).
		WithDownloadHTTPClient(publicHTTPClient)
	gemProvider := gemini.NewProvider(cfg.GoogleAPIKey, aiHTTPClient).
		WithAPIVersion(cfg.GoogleGenAIAPIVersion).
		WithDownloadHTTPClient(publicHTTPClient)
	ocProvider := opencode.NewProvider(cfg.OpenCodeURL, cfg.OpenCodeServerPassword, aiHTTPClient)

	deps := &command.Deps{
		KV:               kv,
		LogsS3:           logsS3,
		Memos:            memosClient,
		OpenRouter:       orProvider,
		GitHubToken:      cfg.GitHubToken,
		GoogleAPIKey:     cfg.GoogleAPIKey,
		HTTPClient:       apiHTTPClient,
		PublicHTTPClient: publicHTTPClient,
	}

	bgCtx, cancelBG := context.WithCancel(context.Background())
	pipe := pipeline.New(pipeline.Options{
		BaseContext:     bgCtx,
		Deps:            deps,
		KV:              kv,
		MainS3:          mainS3,
		Memos:           memosClient,
		Gemini:          gemProvider,
		OpenRouter:      orProvider,
		Decider:         orProvider,
		OpenCode:        ocProvider,
		RateLimitPerMin: cfg.RateLimitPerMin,
	})

	cardRenderer := cards.NewRenderer(cfg.FuzzyMatchURL, cfg.CER, apiHTTPClient)
	bot := telegram.NewBot(telegram.Config{
		BotToken:    cfg.BotToken,
		Cards:       cardRenderer,
		BaseContext: bgCtx,
	}, pipe, tgHTTPClient)
	srv := server.New(server.Options{
		BotToken:              cfg.BotToken,
		OpenRouterAPIKey:      cfg.OpenRouterAPIKey,
		APIToken:              cfg.APIToken,
		TelegramWebhookSecret: cfg.TelegramWebhookSecret,
		MemosWebhookSecret:    cfg.MemosWebhookSecret,
		KV:                    kv,
		Pinger:                kv,
		Memos:                 memosClient,
		Pipeline:              pipe,
		Bot:                   bot,
		HTTPClient:            aiHTTPClient,
		BaseContext:           bgCtx,
	})

	return &App{
		Cfg:          cfg,
		KV:           kv,
		HTTPClient:   aiHTTPClient,
		httpClients:  []*http.Client{aiHTTPClient, publicHTTPClient},
		Memos:        memosClient,
		Pipeline:     pipe,
		Bot:          bot,
		Server:       srv,
		cancelBG:     cancelBG,
		shutdownOTel: shutdownOTel,
	}, nil
}

// Drain stops new background task admissions, then waits up to grace for in-flight
// background work to finish before canceling any remaining detached jobs.
func (a *App) Drain(grace time.Duration) {
	a.Server.Close()
	a.Bot.Close()
	a.Pipeline.Close()

	if grace <= 0 {
		a.cancelBG()
		return
	}
	var wg sync.WaitGroup
	wg.Go(a.Server.Wait)
	wg.Go(a.Bot.Wait)
	wg.Go(a.Pipeline.Wait)

	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()

	timer := time.NewTimer(grace)
	defer timer.Stop()
	select {
	case <-done:
	case <-timer.C:
		slog.Warn("drain timeout exceeded; canceling remaining background tasks", "grace", grace.String())
		a.cancelBG()
		finalWait := time.NewTimer(2 * time.Second)
		defer finalWait.Stop()
		select {
		case <-done:
		case <-finalWait.C:
		}
	}
}

// Close releases background contexts, idle HTTP connections, telemetry exporters, and Redis sockets.
func (a *App) Close() {
	if a.cancelBG != nil {
		a.cancelBG()
	}
	for _, c := range a.httpClients {
		if c != nil {
			c.CloseIdleConnections()
		}
	}
	if a.shutdownOTel != nil {
		shutCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		if err := a.shutdownOTel(shutCtx); err != nil {
			slog.Error("shutdown opentelemetry failed", "err", err)
		}
		cancel()
	}
	if a.KV != nil {
		if err := a.KV.Close(); err != nil {
			slog.Error("close redis failed", "err", err)
		}
	}
}
