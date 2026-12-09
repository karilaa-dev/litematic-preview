#!/usr/bin/env bash
# Authenticode-sign and RFC 3161-timestamp Windows files (PE, MSI, PowerShell)
# with jsign. Runs on Linux, so signing stays a step of the packaging job.
#
#   installer/sign.sh FILE...
#
# Azure Artifact Signing (CI): log in with azure/login, then set
# SIGNING_ENDPOINT, SIGNING_ACCOUNT and SIGNING_PROFILE.
# Local test signing: set JSIGN_KEYSTORE to a PKCS#12 file and JSIGN_STOREPASS.
# JSIGN_JAR selects the jsign jar; SIGNING_TIMESTAMP_URL overrides the TSA.
set -euo pipefail

(($#)) || { echo "usage: $0 FILE..." >&2; exit 1; }
: "${JSIGN_JAR:?set JSIGN_JAR to the jsign jar}"
for f in "$@"; do
    [[ -f $f ]] || { echo "missing $f" >&2; exit 1; }
done

if [[ -n ${JSIGN_KEYSTORE:-} ]]; then
    : "${JSIGN_STOREPASS:?set JSIGN_STOREPASS for $JSIGN_KEYSTORE}"
    store=(--storetype PKCS12 --keystore "$JSIGN_KEYSTORE")
else
    endpoint=${SIGNING_ENDPOINT:?set SIGNING_ENDPOINT}
    endpoint=${endpoint#https://}
    endpoint=${endpoint%%/*}
    JSIGN_STOREPASS=$(az account get-access-token --resource https://codesigning.azure.net --query accessToken -o tsv)
    [[ -n $JSIGN_STOREPASS ]] || { echo "could not get an Azure Artifact Signing token" >&2; exit 1; }
    if [[ -n ${GITHUB_ACTIONS:-} ]]; then
        echo "::add-mask::$JSIGN_STOREPASS"
    fi
    store=(--storetype TRUSTEDSIGNING --keystore "$endpoint" --alias "${SIGNING_ACCOUNT:?}/${SIGNING_PROFILE:?}")
fi
export JSIGN_STOREPASS

java -jar "$JSIGN_JAR" "${store[@]}" --storepass env:JSIGN_STOREPASS \
    --alg SHA-256 --tsaurl "${SIGNING_TIMESTAMP_URL:-http://timestamp.acs.microsoft.com}" --tsmode RFC3161 \
    --replace "$@"
