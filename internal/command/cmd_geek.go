package command

import (
	"context"
	"strings"

	"github.com/xqm32/rachibot/internal/dsl"
	"github.com/xqm32/rachibot/internal/i18n"
	"github.com/xqm32/rachibot/internal/model"
)

func handleCIDR(ctx context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	arg, err := mustNonEmptyArgCtx(ctx, rest, inv.Ref,
		"/x cidr <IP/前缀长度>", "/x cidr 192.168.1.0/24",
		"/x cidr <IP/prefix>", "/x cidr 192.168.1.0/24",
	)
	if err != nil {
		return nil, err
	}
	out, err := formatCIDRInfoLocale(i18n.FromContext(ctx), arg)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleCron(ctx context.Context, d *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	expr, err := mustNonEmptyArgCtx(ctx, rest, inv.Ref,
		"/x cron <分 时 日 月 周>（或 @daily 等宏）", "/x cron */5 * * * *",
		"/x cron <min hour dom month dow> (or macros like @daily)", "/x cron */5 * * * *",
	)
	if err != nil {
		return nil, err
	}
	out, err := formatCronScheduleLocale(i18n.FromContext(ctx), expr, d.now())
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleB64Encode(ctx context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	input := rest
	if input == "" {
		input = inv.Ref
	}
	if input == "" {
		return nil, usageErrorCtx(ctx,
			"/x b64e <文本>（或回复消息）", "/x b64e hello rachibot",
			"/x b64e <text> (or reply to a message)", "/x b64e hello rachibot",
		)
	}
	return textResp(encodeBase64(input)), nil
}

func handleB64Decode(ctx context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	raw, err := mustNonEmptyArgCtx(ctx, rest, inv.Ref,
		"/x b64d <Base64字符串>（或回复消息）", "/x b64d aGVsbG8=",
		"/x b64d <Base64 string> (or reply to a message)", "/x b64d aGVsbG8=",
	)
	if err != nil {
		return nil, err
	}
	out, err := decodeBase64FlexibleLocale(i18n.FromContext(ctx), raw)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleHash(ctx context.Context, _ *Deps, inv dsl.Invocation, rest string) (model.Response, error) {
	algo := "sha256"
	for _, k := range []string{"sha256", "sha384", "sha512", "crc32"} {
		if inv.Tags.Has(k) {
			algo = k
			break
		}
	}
	first, tail := splitArg(rest)
	switch strings.ToLower(first) {
	case "sha256", "sha384", "sha512", "crc32":
		algo = strings.ToLower(first)
		rest = tail
	}
	if rest == "" {
		rest = inv.Ref
	}
	if rest == "" {
		return nil, usageErrorCtx(ctx,
			"/x hash [sha256|sha384|sha512|crc32] <文本>", "/x hash sha256 hello",
			"/x hash [sha256|sha384|sha512|crc32] <text>", "/x hash sha256 hello",
		)
	}
	out, err := computeHashLocale(i18n.FromContext(ctx), algo, rest)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}

func handleUUID(ctx context.Context, _ *Deps, _ dsl.Invocation, rest string) (model.Response, error) {
	out, err := generateUUIDsLocale(i18n.FromContext(ctx), rest)
	if err != nil {
		return nil, err
	}
	return textResp(out), nil
}
