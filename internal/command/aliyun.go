package command

import (
	"errors"

	bssopenapi "github.com/alibabacloud-go/bssopenapi-20171214/v4/client"
	openapi "github.com/alibabacloud-go/darabonba-openapi/v2/client"
	"github.com/aliyun/credentials-go/credentials"
)

// QueryAliyunBalance queries the Alibaba Cloud account's available balance using the official SDK.
func QueryAliyunBalance() (string, error) {
	cred, err := credentials.NewCredential(nil)
	if err != nil {
		return "", err
	}
	endpoint := "business.aliyuncs.com"
	cfg := &openapi.Config{
		Credential: cred,
		Endpoint:   &endpoint,
	}
	client, err := bssopenapi.NewClient(cfg)
	if err != nil {
		return "", err
	}
	resp, err := client.QueryAccountBalance()
	if err != nil {
		return "", err
	}
	if resp == nil || resp.Body == nil || resp.Body.Data == nil || resp.Body.Data.AvailableAmount == nil {
		return "", errors.New("empty balance response")
	}
	return *resp.Body.Data.AvailableAmount, nil
}
