# Security

## Reporting a vulnerability

Report privately through GitHub: open the repository's **Security** tab and
choose **Report a vulnerability**. Please don't open a public issue for
anything that could put a chassis's keys, wallet or documents at risk.

Include the chassis version (the release name, such as `chassis-macos-v18`),
what an attacker needs (a peer on the network, a web page the owner opens,
local access), and the steps to reproduce. You'll get an answer within a
week. There is no bug bounty.

## Supported versions

Only the latest release gets fixes. `install-chassis.sh --update`, or the
newest `.pkg`, brings an install up to date.

## What to report

[HARDENING.md](HARDENING.md) describes the trust model: what each chassis
trusts, which routes are owner-only, and the known gaps. Reports are most
useful where chassis breaks that model, for example:

- a peer, or a page from another origin, gaining write access to a document
  the chassis didn't grant it;
- reading or using a wallet's seed or keys, or moving funds without the
  owner's approval on the wallet page;
- an app reaching another app's storage or the wallet page's origin;
- an install or `--update` accepting a binary or script that wasn't signed
  and published in `brianebert/chassis-releases`;
- a payment checked as made when it wasn't (publishing, create-app, swaps).

A gap HARDENING.md already lists is still worth reporting if you have a
working exploit, since that may change its priority.

## Testing

Test against chassis you run yourself, on testnet or regtest. Don't write to
the network's shared documents or under app names other people use, and
don't spend or lock funds that aren't yours.
