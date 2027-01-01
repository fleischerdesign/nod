{ host, ... }:
{
  config.optFlag = host.label == "a";
}
