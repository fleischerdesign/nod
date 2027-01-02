# nod — Business Plan

> **Status:** Proposed — planning only; prices and targets are untested
> assumptions. Product decisions 2027-01-02 recorded in the
> [product plan](product-plan.md#product-decisions-2027-01-02).
> **Date:** 2026-12-30 (cross-references 2027-01-02)
> **Related:** [product plan](product-plan.md), [roadmap](roadmap.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md).

## Goal

nod should provide a full-time living for its maintainer. The route is paid
support and pilots first, and a hosted service grown from them.

The open-source core stays complete. Revenue comes from operation, convenience
and support, not from withheld features (ADR-069).

## Starting point

- The engine is far along, but the repository has no stars, forks or issues, and
  there are no customer contacts yet.
- The GitHub repository has no description or topics.
- [NixFleet](https://discourse.nixos.org/t/nixfleet-declarative-nixos-fleet-management-with-signed-gitops/77195)
  is very similar and is looking for pilots with NIS2, DORA or ISO 27001 needs.
- [Thymis](https://discourse.nixos.org/t/thymis-web-based-dashboard-and-device-provisioning-for-nixos/54147)
  manages devices with NixOS. A forum user described it as paid above five
  devices.
- Outside Nix, balena and Mender serve device fleets.

## Target customers

nod addresses everyone from individuals to enterprises
([user journeys](user-journeys.md)). The groups play different roles:

| Group | Role for the business | When |
|---|---|---|
| Individuals, NixOS community | Free. Testing, recommendation, reputation | now |
| Nix consultancies, freelancers | Partners and first paid work | now |
| Smaller device makers (about 10 to 200 people): kiosks, signage, gateways, point of sale, measuring devices | First pilots and recurring revenue | now |
| Teams and MSPs | Hosted or supported plans | after the first pilots |
| Enterprises | Contracts with support, self-hosted or dedicated | once references, a security review and reliability records exist |

Enterprise sales are not a starting point: long procurement, audits and support
commitments are hard to carry for one person. Requests are welcome as pilots
with a limited scope.

## Revenue

| Source | When | Notes |
|---|---|---|
| Grants | first | Fund the open core, unlikely to fund the hosted service |
| Setup projects and monthly support | from the first pilot | Main income at the start |
| Hosted service | after pilots | Free for a few devices, then a company plan with a base price |

What €5,000 per month would take, before costs and taxes:

| Model | Needed |
|---|---|
| €3 per device | about 1,700 devices |
| €49 per team | about 100 teams |
| €500 per company, including support | 10 companies |
| €1,000 support retainer | 5 customers |

Ten companies are the most realistic target for one person.

## Grants

| Programme | Amount | Timing |
|---|---|---|
| [NLnet](https://nlnet.nl/propose/) (Restack, CodeSupply) | €5,000–50,000 | Reported deadline 2027-01-03 12:00 CET, then roughly every two months |
| [Prototype Fund](https://www.prototypefund.de/en/application) | €47,500–79,000 for individuals, depending on the source | 2027 round closed 2026-11-30; next probably from October 2027 |

These figures come from search results, not from the programme pages. Some
sources report the NLnet form as closed. Check status and the rules on
generative AI before applying.

## Finding the first customers

- Introduce nod on the NixOS Discourse and help with deployment questions.
- Contact three Nix consultancies.
- List 20 device manufacturers. Job ads mentioning embedded Linux, Yocto or OTA
  updates indicate a current need.
- Attend one meetup or trade fair, for example embedded world in Nuremberg.
- Do not send advertising email without consent. In Germany this is generally
  not permitted, even between businesses.

Questions for first conversations:

1. How do updates reach your devices today?
2. What went wrong last, and what did it cost?
3. Who takes care of it?
4. Who else should I talk to?

The website entrance and validation checkpoint were decided on 2027-01-02 as
product decisions under maintainer delegation (see [product plan § Product
decisions](product-plan.md#product-decisions-2027-01-02)): the public website
leads with device makers/Entrance B while existing NixOS users get a clearly
visible secondary entrance; demand is validated through at least five recorded
structured conversations in M3.3 using the questions above, with the
paying-pilot checkpoint below; no feature investments are made on assumed
demand beyond the demo path.

## Checkpoint

One paying pilot by the end of June 2027 (checkpoint 2027-06-30; product
decision 2027-01-02; tracked in the
[implementation roadmap](implementation-roadmap.md)). Without one, reconsider
the target group before adding features. nod becomes the sole source of income
only once revenue or a grant covers several months of living costs.

## To clarify

- Obligations under the EU Cyber Resilience Act once nod earns money
- Liability, contracts, data processing agreements and insurance
- The name "nod": trademark, domain and discoverability
- Cost of an external security review
